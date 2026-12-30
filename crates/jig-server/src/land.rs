//! `land`: bringing a folder's change onto the trunk.

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::time::Instant;

use jig_core::draft;
use jig_store::Store;
use jig_types::{
    Author, Change, ChangeOp, Entry, EntryKind, ErrorCode, FolderId, Hash, JigError, Manifest,
    RelPath, TxId, TxRecord,
};
use serde_json::{Value, json};

use crate::background;
use crate::batch::{Job, Outcome};
use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::ledger;
use crate::project::{FolderCtx, Project, StoredAs};
use crate::settings::{DEFAULT_MASS_DELETE_MIN, DEFAULT_MASS_DELETE_PERCENT, LandSettings};
use crate::util::Result;

/// How many of the latest records are searched for the one that already holds a draft.
const RECENT_RECORDS: u64 = 2000;

/// Fails with `Conflict` (`details.reason = "changed_since"`) when a path of `expect` was changed by
/// a record after the `@N` it is paired with, up to `tip`: `details.changed` names each path and the
/// latest `@N` that touched it.
pub(crate) fn check_unchanged(store: &Store, expect: &[(RelPath, u64)], tip: TxId) -> Result<()> {
    let Some(oldest) = expect.iter().map(|(_, since)| *since).min() else {
        return Ok(());
    };
    if let Some((_, since)) = expect.iter().find(|(_, since)| *since > tip.0) {
        return Err(JigError::invalid(
            tr!(es: "if_unchanged_since @{since}: el tronco va por @{}", en: "if_unchanged_since @{since}: the trunk is at @{}",
                tip.0
            ),
        ));
    }
    if oldest == tip.0 {
        return Ok(());
    }
    let wanted: BTreeMap<&RelPath, u64> = expect.iter().map(|(p, since)| (p, *since)).collect();
    let mut changed: BTreeMap<&RelPath, u64> = BTreeMap::new();
    for record in store.records(oldest + 1..=tip.0)? {
        for change in &record.changes {
            if let Some((path, since)) = wanted.get_key_value(&change.path)
                && record.id.0 > *since
            {
                changed.insert(path, record.id.0);
            }
        }
    }
    if changed.is_empty() {
        return Ok(());
    }
    let list = changed
        .iter()
        .map(|(p, tx)| tr!(es: "{} (en @{tx})", en: "{} (in @{tx})", p.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    Err(JigError::new(
        ErrorCode::Conflict,
        tr!(es: "cambió desde la versión que se pedía: {list}", en: "changed since the version you asked for: {list}"),
    )
    .with_details(json!({
        "reason": "changed_since",
        "tip": tip.0,
        "changed": changed
            .iter()
            .map(|(p, tx)| json!({"path": p.as_str(), "tx": tx, "since": wanted[*p]}))
            .collect::<Vec<_>>(),
    })))
}

/// What a draft loses, counting a move as nothing (see [`mass_delete_loss`]).
#[derive(Debug, PartialEq, Eq)]
struct DeleteLoss {
    /// Every deleted path.
    deleted: usize,
    /// Deleted paths whose content (and kind) no added path of the draft has.
    unpaired: usize,
    /// Net loss of paths: deletes minus adds.
    net: usize,
    /// What the brake counts: `min(unpaired, net)`.
    lost: usize,
}

/// A rename is a delete plus an add in jig, so only what is really lost counts: the deletes whose
/// content no add of the draft carries (each add pairs with at most one delete of the same
/// content) and, at most, the net drop in the number of paths (a move that also edits keeps the
/// count). Only files and symlinks count; empty directories are ignored.
/// The warning of a change that entered while its folder could not take the trunk.
fn folder_not_updated(tx: u64, e: &JigError) -> Value {
    let said = json!({
        "code": "folder_not_updated",
        "message": tr!(es: "el cambio entró como @{tx}, pero la carpeta no se pudo poner al día: {}", en: "the change landed as @{tx}, but the folder could not be brought up to date: {}", e.message),
        "next": msg!(es: "arregla lo que dice y haz jig sync", en: "fix what it says and run jig sync").get(),
    });
    crate::server::kept_error(said, e)
}

fn mass_delete_loss(mine: &[Change]) -> DeleteLoss {
    let key = |e: &Entry| {
        let class = match e.kind {
            EntryKind::File { .. } => 0u8,
            EntryKind::Symlink | EntryKind::Dir => 1,
        };
        (class, e.hash)
    };
    let mut adds: BTreeMap<_, usize> = BTreeMap::new();
    let mut added = 0usize;
    let mut deletes = Vec::new();
    for c in mine {
        // Empty directories are not files: removing the last file of a folder leaves one behind
        // (an add), which must not offset the files that were lost.
        let is_dir = |e: &Entry| matches!(e.kind, EntryKind::Dir);
        match &c.op {
            ChangeOp::Add(e) | ChangeOp::Delete(e) if is_dir(e) => {}
            ChangeOp::Add(e) => {
                *adds.entry(key(e)).or_default() += 1;
                added += 1;
            }
            ChangeOp::Delete(e) => deletes.push(key(e)),
            ChangeOp::Modify { .. } => {}
        }
    }
    let deleted = deletes.len();
    let mut unpaired = 0usize;
    for k in deletes {
        match adds.get_mut(&k) {
            Some(n) if *n > 0 => *n -= 1,
            _ => unpaired += 1,
        }
    }
    let net = deleted.saturating_sub(added);
    DeleteLoss {
        deleted,
        unpaired,
        net,
        lost: unpaired.min(net),
    }
}

/// Refuses a draft that loses more than `max(mass_delete_min, mass_delete_percent % of the base)`
/// files unless the caller said so or `[land] mass_delete_guard = false` (read from the trunk).
pub(crate) fn guard_mass_delete(
    mine: &[Change],
    base_files: usize,
    settings: &LandSettings,
    allowed: bool,
) -> Result<()> {
    if allowed || !settings.guard_on() {
        return Ok(());
    }
    let loss = mass_delete_loss(mine);
    let limit = settings.mass_delete_limit(base_files);
    if loss.lost <= limit {
        return Ok(());
    }
    let min = settings.mass_delete_min.unwrap_or(DEFAULT_MASS_DELETE_MIN);
    let percent = settings
        .mass_delete_percent
        .unwrap_or(DEFAULT_MASS_DELETE_PERCENT);
    let moved = loss.deleted - loss.lost;
    Err(JigError::invalid(tr!(es: "el borrador pierde {lost} archivos de los {base_files} de la base de la carpeta (borra {deleted}; {moved} se contaron como movimientos o reemplazos); el límite sin confirmar es {limit} (el mayor entre {min} y el {percent} % de la base). Si es intencional, repite con jig land --allow-mass-delete; si el límite no te sirve, ajusta [land] mass_delete_min, mass_delete_percent o mass_delete_guard en jig.toml del tronco", en: "the draft loses {lost} of the {base_files} files in the folder’s base (it deletes {deleted}; {moved} were counted as moves or replacements); the limit without confirmation is {limit} (the larger of {min} and {percent} % of the base). If this is intended, run jig land --allow-mass-delete again; if the limit does not suit you, set [land] mass_delete_min, mass_delete_percent or mass_delete_guard in jig.toml on the trunk",
        lost = loss.lost,
        deleted = loss.deleted,
    ))
    .with_details(json!({
        "reason": "mass_delete",
        "deleted": loss.deleted,
        "lost": loss.lost,
        "moved": moved,
        "base_files": base_files,
        "limit": limit,
    })).with_next("jig land --allow-mass-delete"))
}

/// A change to `jig.toml` must leave a configuration that parses and validates completely.
pub(crate) fn validate_config_change(
    store: &Store,
    new_trunk: &Manifest,
    tip: &Manifest,
) -> Result<()> {
    validate_rule_budget(store, new_trunk, tip)?;
    let path = RelPath::new(CONFIG_FILE)?;
    if new_trunk.get(&path) == tip.get(&path) {
        return Ok(());
    }
    ProjectConfig::from_manifest(store, new_trunk)
        .and_then(|cfg| cfg.validate())
        .map_err(|e| {
            let mut details = json!({"reason": "invalid_config", "why": e.message});
            if let Some(line) = e.details["line"].as_u64() {
                details["line"] = json!(line);
            }
            JigError::invalid(tr!(es: "el cambio a jig.toml no se acepta: {}", en: "the change to jig.toml is not accepted: {}", e.message))
                .with_details(details)
        })
}

/// Refuses a merged tree whose rule files are over their budget, when the change touches them: two
/// drafts that fit can be too much together, and then no folder of the trunk could be scanned.
fn validate_rule_budget(store: &Store, new_trunk: &Manifest, tip: &Manifest) -> Result<()> {
    let rules = |m: &Manifest| -> Vec<(RelPath, Entry)> {
        m.entries
            .iter()
            .filter(|(p, _)| jig_scan::RULE_FILES.contains(&p.file_name()))
            .map(|(p, e)| (p.clone(), *e))
            .collect()
    };
    if rules(new_trunk) == rules(tip) {
        return Ok(());
    }
    jig_scan::TreeRules::of_tree(new_trunk, |entry| store.read(&entry.hash)).map(|_| ())
}

/// The waiting change is in the trunk and this command's went after it: whatever became of the
/// second, the answer names the first.
fn name_waiting(answer: &mut Result<Value>, waiting: (u64, &str), motive: &str) {
    let ours = answer.as_ref().ok().filter(|r| r["landed"] == true);
    let ours = ours.and_then(|r| r["tx"].as_u64()).map(|tx| (tx, motive));
    say(answer, &jig_types::lang::waiting_landed(waiting, ours));
}

/// Adds `said` to the answer, or to the details of its refusal.
fn say(answer: &mut Result<Value>, said: &str) {
    let holder = match answer {
        Ok(response) => response,
        Err(e) => &mut e.details,
    };
    jig_types::lang::add_notice(holder, said);
}

impl Project {
    /// `land(folder, motive)`: the folder's change enters the trunk, or an exact report comes back.
    pub fn land(
        &self,
        request_id: &str,
        folder: &str,
        caller: Option<&str>,
        motive: &str,
        allow_mass_delete: bool,
        retry_resolver: bool,
    ) -> Result<Value> {
        let motive = motive.trim();
        if motive.is_empty() {
            return Err(JigError::invalid(msg!(es: "el motivo del land no puede estar vacío", en: "the land reason cannot be empty").get()));
        }
        let trial = jig_store::Trial::new(false);
        let _coming = self.batcher.announce();
        let mut waited = None;
        let mut unsent = None;
        let mut queue_said = Vec::new();
        let landed = trial.run(|| {
            self.with_folder(folder, |ctx| {
                ctx.check_owner(caller)?;
                if let Some(replayed) = ctx.replay(request_id)? {
                    return Ok(replayed);
                }
                if let Some(queued) = ctx.queued_answer(request_id)? {
                    return Ok(queued);
                }
                // A closed trunk takes no change, but a land that already entered still answers its retry.
                self.ensure_open()?;
                ctx.require_busy()?;
                // A `land` of a replica whose answer never arrived goes first, exactly as it was sent.
                let asked = ctx.p.dossier.extras_for(&ctx.card.id).unwrap_or_default();
                // One saved longer ago than its server remembers may enter twice: a person says so
                // first (`jig` notes the yes on the file).
                let kept = std::fs::metadata(ctx.path().join(".jig/pending.json"))
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|at| at.elapsed().ok());
                if let Some(age) = kept
                    && !asked.dry_run
                    && jig_types::land_answer_forgotten(age)
                {
                    let reason = ctx.waiting_reason()?.unwrap_or_default();
                    let reason = reason.lines().next().unwrap_or_default();
                    let days = age.as_secs() / (24 * 3600);
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "hay un envío pendiente «{reason}» guardado hace {days} días, más de lo que el servidor recuerda: si ya había entrado, enviarlo otra vez podría repetir líneas. No se ha enviado y sigue pendiente. Mira jig log; después, jig land \"por qué\" desde tu terminal pregunta antes de enviarlo, y jig release --discard --drop-pending lo olvida", en: "a land “{reason}” has been waiting for {days} days, longer than the server remembers: if it had already landed, sending it again could repeat lines. It was not sent and is still waiting. Check jig log; then jig land \"why\" from your terminal asks before sending it, and jig release --discard --drop-pending forgets it"),
                    )
                    .with_details(json!({"reason": "pending_old", "days": days}))
                    .with_next("jig log"));
                }
                // A dry run enters nothing, so the waiting one stays where it is and is only named.
                if asked.dry_run {
                    unsent = ctx.waiting_reason()?;
                } else if let Some(replica) = self.replica() {
                    // The queue goes first, in order. Without a connection it stays, and this one
                    // goes behind it.
                    if ctx.queue_active()? {
                        // With nothing new, this command only sends what waits: as it was written.
                        if let Some(author) = asked.author.as_deref()
                            && ctx.queue_lacks_author(author)?
                        {
                            let photo = ctx.photo("land")?;
                            if jig_core::draft(&ctx.draft_base()?, &photo.manifest).is_empty() {
                                return Err(crate::replica::pending_author(author));
                            }
                        }
                        let run = ctx.send_queue(&replica, asked.clobber_guard)?;
                        queue_said = run.said;
                        match run.failed {
                            Some(e) if e.details["reason"] != "offline" => return Err(e),
                            Some(_) => {}
                            // Nothing but what was waiting: its answer is this one's.
                            None => {
                                if let Some(answered) = run.last {
                                    let photo = ctx.photo("land")?;
                                    if jig_core::draft(&ctx.base()?, &photo.manifest).is_empty() {
                                        return Ok(answered);
                                    }
                                }
                            }
                        }
                    }
                    if !ctx.queue_active()? {
                        let resumed = ctx.resume_land(
                            &replica,
                            asked.clobber_guard,
                            asked.author.as_deref(),
                        );
                        match resumed {
                            Ok(Some((reason, answered))) => {
                                if answered["landed"] == true {
                                    waited = answered["tx"].as_u64().map(|tx| (tx, reason));
                                }
                                let photo = ctx.photo("land")?;
                                if jig_core::draft(&ctx.base()?, &photo.manifest).is_empty() {
                                    waited = None;
                                    return Ok(answered);
                                }
                            }
                            Ok(None) => {}
                            // No connection: the one waiting opens the queue and this one follows.
                            Err(e) if e.details["reason"] == "offline" => {
                                if !ctx.queue_waiting()? {
                                    return Err(e);
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                ctx.land_with_resolver(request_id, motive, allow_mass_delete, retry_resolver)
            })
        });
        // A change that entered is answered as such, even when its folder cannot be brought up.
        let mut landed = landed.or_else(|e| self.entered_anyway(folder, request_id, e));
        if let Some((tx, reason)) = waited {
            name_waiting(&mut landed, (tx, &reason), motive);
        }
        if let Some(reason) = unsent {
            say(&mut landed, &jig_types::lang::waiting_unsent(&reason));
        }
        for said in &queue_said {
            say(&mut landed, said);
        }
        // A refusal for room leaves nothing stored.
        if matches!(&landed, Err(e) if e.code == ErrorCode::QuotaExceeded) {
            self.forget_refused(folder, trial.stored(), true);
        }
        landed
    }
}

impl Project {
    /// `land(resume_only)`: what the `land` `request_id` of `folder` answered, if its change is in
    /// the trunk (or waits for approval), with the folder brought up to date; `{resumed: false}`
    /// otherwise. Nothing enters.
    pub(crate) fn resume_land_request(
        &self,
        request_id: &str,
        folder: &str,
        caller: Option<&str>,
    ) -> Result<Value> {
        let found = self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            match ctx.queued_answer(request_id)? {
                Some(queued) => Ok(Some(queued)),
                None => ctx.replay(request_id),
            }
        });
        match found {
            Ok(found) => Ok(found.unwrap_or_else(|| json!({"resumed": false}))),
            Err(e) => self.entered_anyway(folder, request_id, e),
        }
    }

    /// The answer of the `land` `request_id` of `folder` when its change is in the trunk, with `e`
    /// (what failed afterwards) as a warning; otherwise `e`.
    pub(crate) fn entered_anyway(
        &self,
        folder: &str,
        request_id: &str,
        e: JigError,
    ) -> Result<Value> {
        let Ok(Some(entry)) = ledger::lookup(&self.home, request_id) else {
            return Err(e);
        };
        let tx = entry.response.get("tx").and_then(Value::as_u64);
        let manifest = entry.response.get("manifest").and_then(Value::as_str);
        let manifest = manifest.and_then(|h| Hash::from_hex(h).ok());
        let entered = entry.op == "land"
            && tx.is_some_and(|tx| {
                self.store.record(TxId(tx)).is_ok_and(|r| {
                    Some(r.manifest) == manifest && r.folder == Some(FolderId(folder.to_string()))
                })
            });
        match tx {
            Some(tx) if entered => {
                let mut response = entry.response;
                response["warnings"] = json!([folder_not_updated(tx, &e)]);
                Ok(response)
            }
            _ => Err(e),
        }
    }
}

/// What the last looks at packages read, given back after a while without one.
pub(crate) static NAMES: std::sync::LazyLock<jig_core::NameCache> =
    std::sync::LazyLock::new(Default::default);
/// How long [`NAMES`] stays without being used.
const NAMES_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Puts off the moment [`NAMES`] is emptied.
pub(crate) fn keep_names() {
    static USED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    static TASK: std::sync::OnceLock<background::Handle> = std::sync::OnceLock::new();
    *crate::util::lock(&USED) = Some(Instant::now());
    let task = TASK.get_or_init(|| {
        background::spawn(background::Lane::Approvals, 0, None, || {
            let idle = crate::util::lock(&USED).map(|used| used.elapsed());
            match idle {
                Some(idle) if idle < NAMES_IDLE => background::Next::After(NAMES_IDLE - idle),
                _ => {
                    NAMES.clear();
                    crate::draft_names::forget();
                    background::Next::Sleep
                }
            }
        })
    });
    task.wake_in(NAMES_IDLE);
}

/// The warnings of the Go names `mine` declares that `after`, the trunk with the change in, declares
/// again in the same package. It only says so: the change is already in.
pub(crate) fn repeated_names(
    store: &Store,
    cfg: &crate::config::ProjectConfig,
    mine: &[Change],
    after: &Manifest,
) -> Vec<Value> {
    if cfg.names.repeated == Some(false) {
        return Vec::new();
    }
    let found = jig_core::repeated_go_names(mine, after, &NAMES, &mut |hash| store.read(hash).ok());
    if NAMES.bytes() > 0 {
        keep_names();
    }
    found
        .iter()
        .map(|r| {
            let only = if r.tests_only {
                msg!(es: " (falla go test, no go build)", en: " (fails go test, not go build)").get()
            } else {
                ""
            };
            json!({
                "code": "repeated_name",
                "path": r.path,
                "line": r.line,
                "other_path": r.other_path,
                "other_line": r.other_line,
                "name": r.name,
                "message": tr!(es: "«{}» queda declarado dos veces en el mismo paquete: {}:{} (tu cambio) y {}:{}{only}", en: "“{}” is declared twice in the same package: {}:{} (your change) and {}:{}{only}",
                    r.name, r.path, r.line, r.other_path, r.other_line
                ),
                "next": msg!(es: "renombra o quita una de las dos y vuelve a hacer jig land", en: "rename or remove one of the two and run jig land again").get(),
            })
        })
        .collect()
}

/// How many different areas (first two path components) a draft touches before the server says so.
const MIXED_AREAS: usize = 5;

impl FolderCtx<'_> {
    /// What the server notices about a `land` and tells the agent (P14): the task it says it belongs to is
    /// not the folder's, or the draft spreads over many unrelated areas. Always a list, possibly empty.
    fn land_warnings(
        &self,
        extras: &crate::dossier::LandExtras,
        mine: &[Change],
    ) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        if let (Some(declared), Some(own)) = (&extras.declared_task, &self.card.task)
            && declared.trim() != own.trim()
        {
            let policy = self
                .p
                .tip_config()
                .map(|c| c.start.mismatch_policy().to_string())
                .unwrap_or_else(|_| "warn".into());
            let next = tr!(es: "separa lo que no es de «{own}» con jig split --paths <rutas> --task \"{declared}\", o entra con la tarea de la carpeta", en: "split off what does not belong to “{own}” with jig split --paths <paths> --task \"{declared}\", or land with the folder’s task"
            );
            if policy == "refuse" {
                return Err(JigError::invalid(tr!(es: "este land dice ser de «{declared}» pero la carpeta {} es de «{own}»: {next}", en: "this land says it is for “{declared}” but folder {} is for “{own}”: {next}",
                    self.card.id
                ))
                .with_details(json!({"reason": "task_mismatch", "folder_task": own, "declared": declared, "next": next})));
            }
            if policy == "warn" {
                out.push(json!({"code": "task_mismatch", "message": tr!(es: "dices «{declared}» pero la carpeta es de «{own}»", en: "you say “{declared}” but the folder is for “{own}”"), "next": next}));
            }
        }
        let areas: std::collections::BTreeSet<String> = mine
            .iter()
            .map(|c| {
                c.path
                    .as_str()
                    .split('/')
                    .take(2)
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect();
        if areas.len() >= MIXED_AREAS {
            out.push(json!({
                "code": "mixed_areas",
                "message": tr!(es: "el borrador toca {} áreas distintas; si son tareas distintas, sepáralas", en: "the draft touches {} different areas; if they are different tasks, split them", areas.len()),
                "areas": areas.iter().take(12).collect::<Vec<_>>(),
                "next": msg!(es: "jig split --paths <rutas> --task \"otra tarea\"", en: "jig split --paths <paths> --task \"another task\"").get(),
            }));
        }
        Ok(out)
    }

    /// The card the agent declared for this change (contract F6 §2): its notes and links, the links the
    /// server knows (`reapplies`, `resolves_conflict_with`) and the receipt of its own `jig test`.
    fn declared_dossier(
        &self,
        photo: &crate::project::Photo,
        note: Option<&crate::resolve::ResolutionNote>,
    ) -> Result<jig_types::Dossier> {
        use jig_types::{Evidence, Link, LinkKind};
        let extras = self.p.dossier.extras_for(&self.card.id).unwrap_or_default();
        let mut d = self.p.prepare_dossier(&extras)?;
        let l = &self.card.lineage;
        if let Some(who) = extras.mine.as_ref().filter(|w| !w.trim().is_empty()) {
            d.origin = Some(jig_types::AgentOrigin {
                agent_path: who.clone(),
                session: l.session.clone(),
                parent: self.card.agent.clone().filter(|a| a != who),
                subtask: None,
                parent_folder: None,
            });
        } else if l.parent.is_some() || l.session.is_some() {
            d.origin = Some(jig_types::AgentOrigin {
                agent_path: self.card.agent.clone().unwrap_or_default(),
                session: l.session.clone(),
                parent: l.agent_parent.clone(),
                subtask: l.subtask.clone(),
                parent_folder: l.parent.clone(),
            });
        }
        if let Some(of) = self
            .p
            .reapply_intent(&self.card.id, self.card.task.as_deref().unwrap_or(""))
        {
            d.links.push(Link {
                kind: LinkKind::Reapplies,
                to: TxId(of),
            });
        }
        if let Some(revert) = self
            .p
            .repair_intent(&self.card.id, self.card.task.as_deref().unwrap_or(""))
        {
            d.links.push(Link {
                kind: LinkKind::Repairs,
                to: TxId(revert),
            });
        }
        if let Some(note) = note {
            for tx in note.theirs.iter().filter_map(|c| c.tx) {
                d.links.push(Link {
                    kind: LinkKind::ResolvesConflictWith,
                    to: TxId(tx),
                });
            }
        }
        if let Some(test) = self.p.agent_test_receipt(&photo.hash) {
            d.evidence = Some(Evidence {
                agent_test: Some(test),
                ..Evidence::default()
            });
        }
        // A graft this folder carries over (P1): what the `graft` operation set, or what an earlier one
        // left in the card while its clashes were settled by hand.
        d.graft = extras.graft.clone().or_else(|| self.card.graft.clone());
        // Only the identity the server verified: a `Jig-Merged-By` trailer in a pushed commit is what
        // the pusher wrote, so a push does not restore it (an import does, as an administrator's act).
        if let Some(by) = &extras.merged_by {
            d.evidence.get_or_insert_with(Default::default).merged_by = Some(by.clone());
        }
        Ok(d)
    }

    /// The response of an earlier `land` with this request id, if its transaction is in the trunk.
    fn replay(&mut self, request_id: &str) -> Result<Option<Value>> {
        let Some(entry) = ledger::lookup(&self.p.home, request_id)? else {
            return Ok(None);
        };
        if entry.op != "land" {
            return Ok(None);
        }
        if entry.response.get("pending").and_then(Value::as_bool) == Some(true) {
            return Ok(Some(entry.response));
        }
        let (Some(tx), Some(manifest)) = (
            entry.response.get("tx").and_then(Value::as_u64),
            entry.response.get("manifest").and_then(Value::as_str),
        ) else {
            return Ok(None);
        };
        let Ok(record) = self.p.store.record(TxId(tx)) else {
            return Ok(None);
        };
        let same = Hash::from_hex(manifest).is_ok_and(|h| h == record.manifest)
            && record.folder == Some(FolderId(self.card.id.clone()));
        if !same {
            return Ok(None);
        }
        if self.card.base_tx < tx
            && let Err(e) = self.finish_land(&entry, &record)
        {
            let mut response = entry.response;
            response["warnings"] = json!([folder_not_updated(tx, &e)]);
            return Ok(Some(response));
        }
        Ok(Some(entry.response))
    }

    /// Writes the folder a `land` that entered never got to write (the server stopped in between),
    /// from the photo that `land` took (which holds only what it took: the rest stays as draft).
    fn finish_land(&mut self, entry: &ledger::LedgerEntry, record: &TxRecord) -> Result<()> {
        let landed = self.p.store.manifest(record.id)?;
        // The graft the card held entered with it.
        self.card.graft = None;
        let taken = entry.check.as_ref().and_then(|c| c.get("photo"));
        let from = match taken
            .and_then(Value::as_str)
            .and_then(|h| Hash::from_hex(h).ok())
        {
            Some(hash) => self.p.store.read_manifest(&hash)?,
            None => self.photo("land")?.manifest,
        };
        self.rebase_apply(&from, &landed, &landed, record.id)?;
        Ok(())
    }

    fn holds_photo_of(&self, entry: &ledger::LedgerEntry) -> bool {
        let taken = entry.check.as_ref().and_then(|c| c["photo"].as_str());
        let taken = taken.and_then(|h| Hash::from_hex(h).ok());
        taken.is_some_and(|hash| self.card.photos.iter().any(|p| p.manifest == hash))
    }

    /// After a restart: a `land` of this folder whose record is in the trunk and whose folder was
    /// never written is finished now, so that the next command does not send the change again.
    pub(crate) fn finish_interrupted_land(&mut self) -> Result<()> {
        let tip = self.p.store.tip().0;
        let first = (self.card.base_tx + 1)
            .max(tip.saturating_sub(RECENT_RECORDS))
            .max(1);
        if first > tip {
            return Ok(());
        }
        let mine = FolderId(self.card.id.clone());
        let records = self.p.store.records(first..=tip)?;
        let Some(record) = records.iter().rfind(|r| r.folder.as_ref() == Some(&mine)) else {
            return Ok(());
        };
        let manifest = record.manifest.to_hex();
        let entry = ledger::find(&self.p.home, |e| {
            e.op == "land"
                && e.check.as_ref().is_some_and(|c| c["own"] == true)
                && e.response["tx"].as_u64() == Some(record.id.0)
                && e.response["manifest"].as_str() == Some(manifest.as_str())
        });
        // Only a `land` of what this folder held: a `graft` or an approved change names a folder
        // without taking its files.
        match entry {
            // A main folder separated and adopted again has the id of the one before: what that
            // one landed is finished only with a photo this one holds.
            Some(entry) if !self.card.main || self.holds_photo_of(&entry) => {
                self.finish_land(&entry, record)
            }
            Some(_) => Ok(()),
            None => Ok(()),
        }
    }

    /// The oldest-to-newest search for the transaction that holds the folder's draft: the latest
    /// transaction after the folder's base that made each drafted path what the draft says.
    fn containing_tx(&self, mine: &[Change]) -> Result<TxId> {
        let tip = self.p.store.tip();
        let wanted: BTreeMap<&RelPath, Option<Entry>> = mine
            .iter()
            .map(|c| {
                let entry = match &c.op {
                    ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(*e),
                    ChangeOp::Delete(_) => None,
                };
                (&c.path, entry)
            })
            .collect();
        let first = (self.card.base_tx + 1)
            .max(tip.0.saturating_sub(RECENT_RECORDS))
            .max(1);
        let mut found: BTreeMap<&RelPath, u64> = BTreeMap::new();
        for record in self.p.store.records(first..=tip.0)? {
            for change in &record.changes {
                let Some((path, entry)) = wanted.get_key_value(&change.path) else {
                    continue;
                };
                let result = match &change.op {
                    ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(*e),
                    ChangeOp::Delete(_) => None,
                };
                if result == *entry {
                    found.insert(path, record.id.0);
                }
            }
        }
        Ok(TxId(found.values().copied().max().unwrap_or(tip.0)))
    }

    /// Nothing new to commit. With a draft, its content is already in the trunk and the answer names
    /// the transaction that holds it (a retry whose first answer was lost gets the original `@N`).
    pub(crate) fn nothing_to_land(&mut self, mine: &[Change]) -> Result<Value> {
        let mut synced = self.sync_inner("land")?;
        synced["landed"] = json!(false);
        if !mine.is_empty() {
            synced["tx"] = json!(self.containing_tx(mine)?.0);
            synced["already_in_trunk"] = json!(true);
        } else {
            // Nothing of the folder's to enter (contract F7 §2): said as such, with what the sync did
            // to the folder's base, so a script never takes the moved base for a landed change.
            synced["nothing_to_land"] = json!(true);
            synced["base_moved"] = json!(synced["base_tx_before"] != synced["base_tx"]);
        }
        Ok(synced)
    }

    /// The notes file of this `land` (`--notes-file nota.md` inside the folder) is not part of the
    /// change when the trunk does not have it: it leaves the photo the land works on. Returns its path.
    fn leave_out_notes_file(
        &mut self,
        photo: &mut crate::project::Photo,
        base: &Manifest,
    ) -> Result<Option<RelPath>> {
        let Some(rel) = self
            .p
            .dossier
            .extras_for(&self.card.id)
            .and_then(|e| e.notes_file)
            .and_then(|r| RelPath::new(&r).ok())
        else {
            return Ok(None);
        };
        let (_, tip_manifest) = self.p.store.tip_manifest_shared()?;
        if photo.manifest.get(&rel).is_none()
            || base.get(&rel).is_some()
            || tip_manifest.get(&rel).is_some()
        {
            return Ok(None);
        }
        photo.manifest.entries.remove(&rel);
        photo.hash = self.p.store.put_manifest(&photo.manifest)?;
        Ok(Some(rel))
    }

    /// One try at landing the folder's change (the resolver, when on, calls it again after it
    /// resolved a conflict).
    pub(crate) fn land_once(
        &mut self,
        request_id: &str,
        motive: &str,
        allow_mass_delete: bool,
    ) -> Result<Value> {
        let mut photo = self.photo("land")?;
        let left = self.marks_left(&photo.manifest);
        if !left.is_empty() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} todavía tiene marcas de choque de jig sin resolver: edita cada tramo marcado y cierra con jig resolve <ruta> (o elige --mine / --theirs)", en: "{} still has unresolved jig clash markers: edit each marked section and finish with jig resolve <path> (or choose --mine / --theirs)",
                    left.join(", ")
                ),
            )
            .with_details(json!({"reason": "marks_left", "paths": left})).with_next(msg!(es: "jig resolve <ruta>", en: "jig resolve <path>").get()));
        }
        let base = self.draft_base()?;
        // Entering brings the trunk's changes into the folder afterwards: refused now if it cannot.
        self.check_respelling(&base, &self.p.store.tip_manifest_shared()?.1)?;
        let notes_file = self.leave_out_notes_file(&mut photo, &base)?;
        let (motive, note) = self.motive_with_note(&photo.manifest, motive);
        let motive = motive.as_str();
        let extras = self.p.dossier.extras_for(&self.card.id).unwrap_or_default();
        let (full, full_hash) = (photo.manifest.clone(), photo.hash);
        let mut mine = draft(&base, &photo.manifest);
        let mut kept_back: Vec<Change> = Vec::new();
        let mut warnings = self.land_warnings(&extras, &mine)?;
        let mut shared_report: Option<Value> = None;
        // `a,b,c` is not a list here (a name may hold a comma): one that names nothing is refused,
        // and not left out in silence beside paths that do match.
        for p in (extras.paths.iter()).filter(|p| p.contains(',') && !p.contains('{')) {
            if crate::subagent::select_paths(&mine, std::slice::from_ref(p))?.is_empty() {
                return Err(JigError::invalid(tr!(es: "ninguna ruta del borrador coincide con {p}; varias rutas van separadas por espacios, no por comas", en: "no path in the draft matches {p}; several paths are separated by spaces, not by commas"
                ))
                .with_details(json!({"reason": "comma_paths", "path": p})));
            }
        }
        let selection: Option<std::collections::BTreeSet<String>> = if let Some(who) = &extras.mine
        {
            let sel = self.authorship_selection(who, extras.with_shared, &mine)?;
            let mut chosen = sel.chosen;
            if !extras.paths.is_empty() {
                let wanted = crate::subagent::select_paths(&mine, &extras.paths)?;
                chosen.retain(|p| wanted.contains(p.as_str()));
            }
            if chosen.is_empty() {
                return Err(JigError::invalid(tr!(es: "nada del borrador es atribuible a {who} (compartidos: {}, sin atribuir: {}, de otros: {}); mira jig status", en: "nothing in the draft can be attributed to {who} (shared: {}, unattributed: {}, others’: {}); see jig status",
                    sel.shared.len(),
                    sel.unattributed.len(),
                    sel.others.len()
                ))
                .with_details(json!({
                    "reason": "nothing_mine",
                    "shared": sel.shared,
                    "unattributed": sel.unattributed,
                    "others": sel.others,
                    "next": msg!(es: "jig land --mine --with-shared entra también lo que tocaste junto con otros; lo sin atribuir se entra con jig land --paths <ruta>", en: "jig land --mine --with-shared also lands what you touched along with others; what is unattributed lands with jig land --paths <path>").get(),
                })).with_next("jig status"));
            }
            shared_report = Some(json!({
                "agent": who,
                "shared": sel.shared,
                "unattributed": sel.unattributed,
                "others": sel.others,
            }));
            Some(chosen)
        } else if !extras.paths.is_empty() {
            let chosen = crate::subagent::select_paths(&mine, &extras.paths)?;
            if chosen.is_empty() {
                return Err(JigError::invalid(tr!(es: "ninguna ruta del borrador coincide con {}; mira jig status", en: "no path in the draft matches {}; see jig status",
                    extras.paths.join(", ")
                ))
                .with_next("jig status"));
            }
            Some(chosen)
        } else {
            None
        };
        if let Some(chosen) = selection {
            let mut part = photo.manifest.clone();
            for c in mine.iter().filter(|c| !chosen.contains(c.path.as_str())) {
                match base.entries.get(&c.path) {
                    Some(e) => part.entries.insert(c.path.clone(), *e),
                    None => part.entries.remove(&c.path),
                };
                kept_back.push(c.clone());
            }
            photo.manifest = part;
            photo.hash = self.p.store.put_manifest(&photo.manifest)?;
            mine.retain(|c| chosen.contains(c.path.as_str()));
        }
        photo.manifest.check_new_names(&base)?;
        let tip_config = self.p.tip_config()?;
        let land_settings = tip_config.land.clone();
        warnings.extend(crate::landfilter::screen(
            &self.p.store,
            &land_settings,
            self.p.widens_filter(),
            &mine,
        )?);
        let task = (extras.record_task.as_ref()).or(self.card.task.as_ref());
        let texts = [
            ("motivo", motive),
            ("tarea", task.map_or("", String::as_str)),
            ("notas", extras.notes.as_deref().unwrap_or("")),
        ];
        let people: Vec<&str> = [extras.author.as_deref(), self.card.human.as_deref()]
            .into_iter()
            .chain([self.card.responsible.as_ref().map(|r| r.id.as_str())])
            .flatten()
            .collect();
        warnings.extend(crate::landfilter::secret_gate(
            self.p,
            &tip_config,
            &mine,
            &texts,
            &people,
        )?);
        let words = crate::landfilter::private_words(&self.p.home);
        warnings.extend(crate::landfilter::private_gate(
            self.p, &words, &mine, &texts,
        )?);
        self.p.check_land_size(&base, &mine)?;
        self.p.store.check_new_entries(&mine)?;
        if mine.iter().any(|c| !matches!(c.op, ChangeOp::Delete(_))) {
            self.p.check_quota()?;
        }
        // Not asked of what a person already wrote elsewhere (Git, a graft) or approved.
        if extras.clobber_guard
            && extras.git.is_none()
            && extras.graft.is_none()
            && self.preapproved.is_none()
        {
            crate::clobber::guard(
                self.p,
                &tip_config,
                self.card.base_tx,
                &mine,
                &extras.replace,
            )?;
        }
        if extras.dry_run {
            return Ok(json!({
                "dry_run": true,
                "would_land": mine.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
                "stays_as_draft": kept_back.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
                "authorship": shared_report,
                "warnings": warnings,
            }));
        }
        // Said early (before the change can be held for approval) and again, for good, when the batch enters.
        let mut expect: BTreeMap<RelPath, u64> = BTreeMap::new();
        if let Some(since) = extras.unchanged_since {
            expect.extend(mine.iter().map(|c| (c.path.clone(), since)));
        }
        for (path, since) in &extras.unchanged_paths {
            expect.insert(RelPath::new(path)?, *since);
        }
        let expect: Vec<(RelPath, u64)> = expect.into_iter().collect();
        check_unchanged(&self.p.store, &expect, self.p.store.tip())?;
        let landed_paths: Vec<String> = mine.iter().map(|c| c.path.as_str().to_string()).collect();
        let base_copy = (!kept_back.is_empty()).then(|| base.clone());
        guard_mass_delete(&mine, base.len(), &land_settings, allow_mass_delete)?;
        self.require_test_for_reverted(&mine, &photo)?;
        let mut dossier = self.declared_dossier(&photo, note.as_ref())?;
        if !warnings.is_empty() {
            let codes: Vec<String> = (warnings.iter())
                .filter_map(crate::landfilter::ficha_line)
                .collect();
            dossier
                .evidence
                .get_or_insert_with(Default::default)
                .warnings = codes;
        }
        // Worked out before the change is in: the trunk it would be compared with has it after.
        let in_drafts = self.p.draft_warnings(&self.card, &mine);
        // The trunk of a replica is written by its server: the change goes there.
        if let Some(replica) = self.p.replica() {
            let out = crate::replica::Outgoing {
                motive,
                task: extras
                    .record_task
                    .clone()
                    .or_else(|| self.card.task.clone())
                    .unwrap_or_default(),
                allow_mass_delete,
                replace: &extras.replace,
                clobber_guard: extras.clobber_guard,
                review: extras.review.clone(),
                author: extras.author.as_deref(),
                expect: &expect,
                dossier: &dossier,
                request: request_id,
            };
            let mut response = self.land_replica(&replica, &mine, out)?;
            crate::draft_names::add_warnings(&mut response, in_drafts);
            if kept_back.is_empty() && self.card.graft.take().is_some() {
                self.save()?;
            }
            if let Some(rel) = notes_file {
                let removed = std::fs::remove_file(self.path().join(rel.as_str())).is_ok();
                response["notes_file"] = json!({"path": rel.as_str(), "removed": removed});
            }
            return Ok(response);
        }
        if let Some(held) =
            self.hold_for_approval(request_id, motive, &photo, &base, &mine, &expect, &dossier)?
        {
            return Ok(held);
        }
        let (reply, inbox) = std::sync::mpsc::channel();
        let job = Job {
            request_id: request_id.to_string(),
            folder: self.card.id.clone(),
            photo_hash: photo.hash,
            base: std::sync::Arc::new(base),
            photo: std::sync::Arc::new(photo.manifest.clone()),
            base_tx: self.card.base_tx,
            mine: mine.iter().map(|c| c.path.clone()).collect(),
            expect,
            motive: motive.to_string(),
            task: extras
                .record_task
                .clone()
                .or_else(|| self.card.task.clone())
                .unwrap_or_default(),
            author: crate::gitbridge::author_for(
                &dossier,
                Author {
                    agent: extras
                        .mine
                        .clone()
                        .filter(|who| !who.trim().is_empty())
                        .or_else(|| self.card.agent.clone())
                        .or_else(|| extras.caller.clone().filter(|_| self.card.main))
                        .unwrap_or_else(|| "agent".into()),
                    model: self.card.model.clone(),
                    human: extras
                        .author
                        .clone()
                        .or_else(|| self.preapproved.clone())
                        .or_else(|| self.card.human.clone()),
                    responsible: self.card.responsible.clone(),
                },
            ),
            approved_by: self.preapproved.clone(),
            dossier,
            group: None,
            judge_exact: false,
            writer: crate::writer::Writer::current(),
            lang: jig_types::lang::current(),
            enqueued: Instant::now(),
            reply,
        };
        match self.p.submit(job, &inbox) {
            Ok(Outcome::Empty) => {
                self.drop_note();
                // The clashes were settled as the trunk already had it: no graft is left to close.
                if kept_back.is_empty() && self.card.graft.take().is_some() {
                    self.save()?;
                }
                self.nothing_to_land(&mine)
            }
            Ok(Outcome::Landed(landed)) => {
                // The change is in the trunk: the folder takes the trunk as of its own `@N`. What
                // the agent edited meanwhile stays (`apply` skips it and the base keeps its entry).
                // It is in: what fails from here on is said beside that, never instead of it.
                warnings.extend(repeated_names(
                    &self.p.store,
                    &tip_config,
                    &mine,
                    &landed.after,
                ));
                warnings.extend(in_drafts);
                let updated = if let Some(base_copy) = &base_copy {
                    // Only part of the draft entered: the rest stays as draft, still measured against the old
                    // base, so a later `sync` merges it with whatever the trunk did to those paths.
                    let mut to = (*landed.after).clone();
                    let mut new_base = (*landed.after).clone();
                    for c in &kept_back {
                        match full.entries.get(&c.path) {
                            Some(e) => to.entries.insert(c.path.clone(), *e),
                            None => to.entries.remove(&c.path),
                        };
                        match base_copy.entries.get(&c.path) {
                            Some(e) => new_base.entries.insert(c.path.clone(), *e),
                            None => new_base.entries.remove(&c.path),
                        };
                    }
                    let known = StoredAs {
                        from: Some(full_hash),
                        to: None,
                    };
                    self.rebase_apply_stored(&full, &to, &new_base, TxId(landed.tx), known)
                } else {
                    // The scan stored the one and the batch the other.
                    let known = StoredAs {
                        from: Some(photo.hash),
                        to: (landed.response["manifest"].as_str())
                            .and_then(|h| Hash::from_hex(h).ok()),
                    };
                    self.rebase_apply_stored(
                        &photo.manifest,
                        &landed.after,
                        &landed.after,
                        TxId(landed.tx),
                        known,
                    )
                };
                if let Err(e) = updated {
                    warnings.push(folder_not_updated(landed.tx, &e));
                }
                // The whole draft entered, and the graft record with it: a later `land` must not
                // carry it again. A partial `land` keeps it for the rest.
                if kept_back.is_empty()
                    && self.card.graft.take().is_some()
                    && let Err(e) = self.save()
                {
                    warnings.push(folder_not_updated(landed.tx, &e));
                }
                self.p.clear_reapply_intent(&self.card.id);
                if kept_back.is_empty() {
                    self.authorship_forget(None);
                } else {
                    self.authorship_forget(Some(&landed_paths));
                }
                let mut response = landed.response;
                if let Some(report) = shared_report.take() {
                    response["authorship"] = report;
                }
                if !warnings.is_empty() {
                    response["warnings"] = Value::Array(std::mem::take(&mut warnings));
                }
                if !kept_back.is_empty() {
                    response["stays_as_draft"] = json!(
                        kept_back
                            .iter()
                            .map(|c| c.path.as_str())
                            .collect::<Vec<_>>()
                    );
                }
                if let Some(rel) = notes_file {
                    let removed = std::fs::remove_file(self.path().join(rel.as_str())).is_ok();
                    response["notes_file"] = json!({"path": rel.as_str(), "removed": removed});
                }
                if let Some(note) = &note {
                    self.finish_note(landed.tx, note, &mut response);
                }
                Ok(response)
            }
            Err(e) => {
                if e.code == ErrorCode::CheckFailed {
                    // Like a refused check always did: the folder holds the trunk plus the change.
                    let _ = self.sync_inner("land");
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(content: &str) -> Entry {
        Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(content.as_bytes()),
            size: content.len() as u64,
            mode: None,
        }
    }

    fn change(path: &str, op: ChangeOp) -> Change {
        Change {
            path: RelPath::new(path).unwrap(),
            op,
        }
    }

    fn deletes(n: usize) -> Vec<Change> {
        (0..n)
            .map(|i| {
                change(
                    &format!("old/f{i}"),
                    ChangeOp::Delete(entry(&i.to_string())),
                )
            })
            .collect()
    }

    fn moves(n: usize, edit: bool) -> Vec<Change> {
        let mut v = deletes(n);
        for i in 0..n {
            let content = if edit {
                format!("{i} editado")
            } else {
                i.to_string()
            };
            v.push(change(&format!("new/f{i}"), ChangeOp::Add(entry(&content))));
        }
        v
    }

    fn refused(mine: &[Change], base: usize, s: &LandSettings, allow: bool) -> Option<Value> {
        guard_mass_delete(mine, base, s, allow)
            .err()
            .map(|e| e.details)
    }

    #[test]
    fn moving_identical_files_is_not_a_loss() {
        let s = LandSettings::default();
        assert!(refused(&moves(100, false), 110, &s, false).is_none());
        let loss = mass_delete_loss(&moves(100, false));
        assert_eq!((loss.deleted, loss.unpaired, loss.lost), (100, 0, 0));
    }

    #[test]
    fn moving_and_editing_keeps_the_file_count() {
        let s = LandSettings::default();
        assert!(refused(&moves(100, true), 110, &s, false).is_none());
        let loss = mass_delete_loss(&moves(100, true));
        assert_eq!((loss.unpaired, loss.net, loss.lost), (100, 0, 0));
    }

    #[test]
    fn deleting_without_adds_is_stopped_unless_allowed() {
        let s = LandSettings::default();
        let d = refused(&deletes(100), 110, &s, false).expect("stopped");
        assert_eq!(d["reason"], "mass_delete");
        assert_eq!(d["deleted"], 100);
        assert_eq!(d["lost"], 100);
        assert_eq!(d["moved"], 0);
        assert_eq!(d["limit"], 33);
        assert_eq!(d["base_files"], 110);
        assert!(refused(&deletes(100), 110, &s, true).is_none());
    }

    #[test]
    fn deleting_one_hundred_and_adding_one_is_stopped() {
        let mut v = deletes(100);
        v.push(change("new/x", ChangeOp::Add(entry("otra cosa"))));
        let d = refused(&v, 110, &LandSettings::default(), false).expect("stopped");
        assert_eq!(d["lost"], 99);
        assert_eq!(d["deleted"], 100);
    }

    #[test]
    fn each_add_pairs_with_one_delete_only() {
        // Ten deletes of the same content, one add of it: nine are lost.
        let mut v: Vec<Change> = (0..10)
            .map(|i| change(&format!("a/{i}"), ChangeOp::Delete(entry("igual"))))
            .collect();
        v.push(change("b/x", ChangeOp::Add(entry("igual"))));
        let loss = mass_delete_loss(&v);
        assert_eq!(
            (loss.deleted, loss.unpaired, loss.net, loss.lost),
            (10, 9, 9, 9)
        );
    }

    #[test]
    fn empty_directories_are_not_counted_at_all() {
        let dir = Entry {
            kind: EntryKind::Dir,
            hash: EntryKind::DIR_HASH,
            size: 0,
            mode: None,
        };
        let v = vec![
            change("d", ChangeOp::Delete(dir)),
            change("f", ChangeOp::Add(entry(""))),
        ];
        let loss = mass_delete_loss(&v);
        assert_eq!((loss.deleted, loss.unpaired, loss.net), (0, 0, 0));
    }

    #[test]
    fn the_guard_can_be_off_and_limits_are_custom() {
        let off = LandSettings {
            mass_delete_guard: Some(false),
            ..Default::default()
        };
        assert!(refused(&deletes(100), 110, &off, false).is_none());
        let strict = LandSettings {
            mass_delete_min: Some(5),
            mass_delete_percent: Some(0),
            ..Default::default()
        };
        assert!(refused(&deletes(5), 1000, &strict, false).is_none());
        let d = refused(&deletes(6), 1000, &strict, false).expect("stopped");
        assert_eq!(d["limit"], 5);
        let lax = LandSettings {
            mass_delete_percent: Some(100),
            ..Default::default()
        };
        assert!(refused(&deletes(100), 110, &lax, false).is_none());
    }

    #[test]
    fn the_message_says_what_to_do() {
        let e = guard_mass_delete(&deletes(100), 110, &LandSettings::default(), false).unwrap_err();
        assert!(e.message.contains("pierde 100 archivos"), "{}", e.message);
        assert!(e.message.contains("--allow-mass-delete"));
        assert!(e.message.contains("[land]"));
    }
}

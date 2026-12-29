//! Carrying a change from one trunk to another (petition P1 §5.4, P16 R1): `jig graft`.
//!
//! A graft takes the change of the origin (one record, the changes of a range, or the net of a range
//! with `--squash`), reapplies each step with the usual three-way merge onto the tip of the
//! destination and lands it through the queue of `land`, with a `graft` link to where it came from.
//! It never adds a parent: the link is metadata. No file is uploaded or downloaded.
//!
//! - Without `folder` (`project`, and `trunk` for the destination) it is all or nothing: a clash in
//!   any step answers `Conflict` `merge` and keeps nothing; a range enters as consecutive changes of
//!   one batch. A range that would be held for approval asks for `squash` (`needs_squash`).
//! - With `folder` (until the folders leave the server) the folder is brought to the tip; a clean
//!   graft enters the same way, and a clashing one leaves marks:
//!
//! - A clean graft enters at once. `exact` says whether what entered is exactly the change of the
//!   origin: no clash was settled by hand and nothing of the destination was merged into it.
//! - A graft that clashes writes the marks `sync` writes into the folder and stops. The folder keeps
//!   the graft in its card; `jig resolve <path>` and `jig land` close it, with `exact: false`.
//! - A change already grafted to the destination is refused (`again` forces it).
//! - `dry_run` only says whether it would clash: nothing in the folder or the trunk changes.

// lang:begin

use jig_types::{msg, tr};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Instant;

use jig_core::{DEFAULT_MAX_BYTES, FileConflict, diff, draft, merge_files, merge3_lines_marked};
use jig_types::{
    Author, Change, ChangeOp, Dossier, EntryKind, ErrorCode, Graft, JigError, Manifest, RelPath,
    TxId, TxKind,
    trunk::{self, PRINCIPAL, TxRef},
};
use serde_json::{Value, json};

use crate::approval::{NewApproval, change_rows_of};
use crate::batch::{Job, Outcome};
use crate::card::MarkedFile;
use crate::ledger::{self, LedgerEntry};
use crate::project::{FolderCtx, Project};
use crate::rulemerge::MergeKit;
use crate::server::{Server, land_extras};
use crate::util::{Args, Result, lock};

/// How many times a graft is merged again when the destination moves under it.
const MOVED_RETRIES: usize = 5;
/// The most records of the destination searched for who changed a clashing path.
const RECENT_RECORDS: u64 = 2000;

/// A change or range of one trunk, as a request names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub trunk: String,
    pub from: u64,
    pub to: u64,
}

impl Source {
    /// `v1@12`, `v1@10..v1@20` or `v1@10..20`.
    pub(crate) fn parse(text: &str) -> Result<Source> {
        let bad = || {
            JigError::invalid(
                tr!(es: "origen de injerto inválido {text:?}: escribe tronco@N (un cambio) o tronco@A..tronco@B (un rango), por ejemplo v1@12 o v1@10..v1@20", en: "invalid graft source {text:?}: write trunk@N (one change) or trunk@A..trunk@B (a range), for example v1@12 or v1@10..v1@20"
                ),
            )
        };
        let number = |t: &str| {
            t.trim()
                .trim_start_matches('@')
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
        };
        let (a, b) = match text.split_once("..") {
            Some((a, b)) => (a, Some(b)),
            None => (text, None),
        };
        let first = TxRef::parse(a).ok_or_else(bad)?;
        let trunk = first.trunk.clone().ok_or_else(bad)?;
        let from = number(&first.what).ok_or_else(bad)?;
        let to = match b {
            None => from,
            Some(b) => match TxRef::parse(b) {
                Some(r) => {
                    if r.trunk.as_deref().is_some_and(|t| t != trunk) {
                        return Err(JigError::invalid(
                            msg!(es: "un rango de injerto es de un solo tronco: tronco@A..tronco@B", en: "a graft range is within one trunk: trunk@A..trunk@B").get(),
                        ));
                    }
                    number(&r.what).ok_or_else(bad)?
                }
                None => number(b).ok_or_else(bad)?,
            },
        };
        if to < from {
            return Err(bad());
        }
        Ok(Source { trunk, from, to })
    }
}

/// What `grafts_into` has read: the grafts up to `@read_to`.
#[derive(Debug, Default)]
pub(crate) struct GraftIndex {
    read_to: u64,
    entered: Vec<(u64, Graft)>,
}

impl Project {
    /// Grafts already entered in this trunk, newest last: `(tx here, graft)`.
    pub(crate) fn grafts_into(&self) -> Vec<(u64, Graft)> {
        let tip = self.store.tip().0;
        let mut index = lock(&self.grafts);
        if index.read_to < tip
            && let Ok(records) = self.store.records(index.read_to + 1..=tip)
        {
            for r in records {
                if let Some(g) = r.dossier.graft {
                    index.entered.push((r.id.0, g));
                }
            }
            index.read_to = tip;
        }
        index.entered.clone()
    }

    /// Where the changes of this trunk were grafted: `(trunk, tx there, graft)` for every record that
    /// carries a graft from here, in the other trunks of the project.
    pub(crate) fn grafted_to_of(&self, tx: Option<u64>) -> Vec<(String, u64, Graft)> {
        let mut out = Vec::new();
        for name in self.family.names() {
            if name == self.trunk() {
                continue;
            }
            let Some(other) = self.family.get(&name) else {
                continue;
            };
            for (dest_tx, g) in other.grafts_into() {
                if g.trunk == self.trunk() && tx.is_none_or(|t| g.from <= t && t <= g.to) {
                    out.push((name.clone(), dest_tx, g));
                }
            }
        }
        out
    }

    /// The records of this trunk that no graft to `dest` carries over yet, as ranges `(from, to)`.
    /// The first record of a trunk (its birth) is not a change to carry over, and neither is one that
    /// was grafted here from `dest`: `dest` already has it, also when its clashes were settled by hand.
    pub(crate) fn pending_graft(&self, dest: &Project) -> Vec<(u64, u64)> {
        let done: Vec<(u64, u64)> = dest
            .grafts_into()
            .into_iter()
            .filter(|(_, g)| g.trunk == self.trunk())
            .map(|(_, g)| (g.from, g.to))
            .collect();
        let came_from_dest: Vec<u64> = self
            .grafts_into()
            .into_iter()
            .filter(|(_, g)| g.trunk == dest.trunk())
            .map(|(tx, _)| tx)
            .collect();
        let tip = self.store.tip().0;
        let first = if self.trunk() == PRINCIPAL { 1 } else { 2 };
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for tx in first..=tip {
            if came_from_dest.contains(&tx) || done.iter().any(|(a, b)| *a <= tx && tx <= *b) {
                continue;
            }
            match ranges.last_mut() {
                Some((_, to)) if *to + 1 == tx => *to = tx,
                _ => ranges.push((tx, tx)),
            }
        }
        ranges
    }
}

impl Server {
    /// `graft(project | folder, source, motive, squash?, again?, author?, notes?, links?,
    /// allow_mass_delete?, dry_run?)`.
    pub(crate) fn graft_op(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let folder = args.opt_str("folder")?;
        let project = match folder {
            Some(f) => self.folder_project(f)?,
            None => self.project(args.str("project")?)?,
        };
        let source = Source::parse(args.str("source")?)?;
        let origin = self.trunk_project(project.base_name(), &source.trunk)?;
        let motive = args.str("motive")?.trim().to_string();
        if motive.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "el motivo del injerto no puede estar vacío", en: "the graft reason cannot be empty").get(),
            ));
        }
        // A retry answers what the first try did, even if the trunk closed meanwhile.
        if folder.is_none()
            && let Some(entry) = ledger::lookup(&self.home, request_id)?
            && entry.op == "graft"
        {
            return Ok(entry.response);
        }
        project.ensure_open()?;
        // Refused before anything is touched: a delegated author without `act_as`, long notes.
        let extras = land_extras(args, false)?;
        if let Some(n) = extras.notes.as_deref()
            && n.len() > crate::dossier::NOTES_MAX_BYTES
        {
            return Err(JigError::invalid(tr!(es: "las notas pesan {} bytes; el tope es {}", en: "the notes are {} bytes; the limit is {}",
                n.len(),
                crate::dossier::NOTES_MAX_BYTES
            ))
            .with_details(json!({"reason": "notes_too_large", "bytes": n.len()})));
        }
        let req = GraftRequest {
            request_id,
            motive: &motive,
            squash: args.flag("squash"),
            again: args.flag("again"),
            allow_mass_delete: args.flag("allow_mass_delete"),
            dry_run: args.flag("dry_run"),
            extras,
        };
        let agent = args.opt_str("agent")?;
        let steps = project.graft_steps(&origin, &source, req.squash, req.again)?;
        if let Some(folder) = folder {
            return project.with_folder(folder, |ctx| {
                ctx.check_owner(agent)?;
                ctx.graft(&origin, &source, &steps, &req)
            });
        }
        let responsible = crate::caller::responsible_of(args)?;
        if responsible.is_none() && project.tip_config()?.project.require_responsible {
            return Err(JigError::forbidden(
                msg!(es: "este proyecto exige un responsable del agente ([project] require_responsible) y esta identidad no lo tiene", en: "this project requires someone responsible for the agent ([project] require_responsible) and this identity has none").get(),
                "responsible",
                msg!(es: "declara JIG_RESPONSIBLE=<id> (o --responsible <id>), o entra con un token que lleve la reclamación responsible", en: "set JIG_RESPONSIBLE=<id> (or --responsible <id>), or land with a token that carries the responsible claim").get(),
            ));
        }
        let who = GraftWho {
            folder: String::new(),
            task: args.opt_str("task")?.unwrap_or("injerto").to_string(),
            author: Author {
                agent: agent.unwrap_or("agent").to_string(),
                model: args.opt_str("model")?.map(str::to_string),
                human: req
                    .extras
                    .author
                    .clone()
                    .or_else(|| args.opt_str("human").ok().flatten().map(str::to_string)),
                responsible,
            },
        };
        let response = project.graft_trunk(&origin, &source, &steps, &req, &who)?;
        if !req.dry_run && !request_id.is_empty() {
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: "graft".into(),
                    response: response.clone(),
                    check: None,
                },
                true,
            )?;
        }
        Ok(response)
    }
}

/// The `zones` of a `dry_run`: the name of each zone that would hold the change, or the kind of the
/// reason when it is not a zone (`command`, `policy`, `config`).
pub(crate) fn zone_names(reasons: &[Value]) -> Vec<Value> {
    reasons
        .iter()
        .map(|r| {
            if r["zone"].is_null() {
                r["kind"].clone()
            } else {
                r["zone"].clone()
            }
        })
        .collect()
}

/// Who a graft without a working folder of its own enters as.
struct GraftWho {
    /// The folder the change is recorded under; empty without one.
    folder: String,
    task: String,
    author: Author,
}

/// The destination's tip with every step of a graft merged onto it, in memory.
pub(crate) struct Merged {
    pub(crate) tip: TxId,
    pub(crate) tip_manifest: Manifest,
    /// Per step, the origin's trees before and after it.
    pub(crate) steps: Vec<(Manifest, Manifest)>,
    /// The destination after the steps that merged.
    pub(crate) result: Manifest,
    /// The destination after each of those steps.
    pub(crate) results: Vec<Manifest>,
    /// The first step that clashes, and where.
    pub(crate) clash: Option<(u64, Vec<FileConflict>)>,
}

impl Project {
    /// The steps a graft of `source` into this trunk takes, after what can be refused up front.
    fn graft_steps(
        &self,
        origin: &Project,
        source: &Source,
        squash: bool,
        again: bool,
    ) -> Result<Vec<(u64, u64)>> {
        if origin.name == self.name {
            return Err(JigError::invalid(
                msg!(es: "un injerto lleva un cambio de otro tronco: el origen es este mismo", en: "a graft carries a change from another trunk: the source is this same one").get(),
            ));
        }
        let tip = origin.store.tip().0;
        if source.to > tip {
            return Err(JigError::not_found(
                tr!(es: "{} no existe: el tronco {} llega a @{tip}", en: "{} does not exist: trunk {} goes up to @{tip}",
                    trunk::label(&source.trunk, source.to),
                    source.trunk
                ),
            ));
        }
        // What is carried over: a record born with the trunk has nothing to carry.
        for tx in source.from..=source.to {
            if origin.store.record(TxId(tx))?.kind == TxKind::Origin {
                return Err(JigError::invalid(
                    tr!(es: "{} es el nacimiento del tronco {}: no es un cambio que injertar", en: "{} is the birth of trunk {}: it is not a change to graft",
                        trunk::label(&source.trunk, tx),
                        source.trunk
                    ),
                ));
            }
        }
        if !again {
            let hit = self.grafts_into().into_iter().find(|(_, g)| {
                g.trunk == source.trunk && g.from <= source.to && source.from <= g.to
            });
            if let Some((tx, g)) = hit {
                return Err(JigError::invalid(tr!(es: "{} ya está injertado en {} como @{tx}; --again lo injerta otra vez", en: "{} is already grafted into {} as @{tx}; --again grafts it again",
                    trunk::label(&source.trunk, g.from),
                    self.trunk()
                ))
                .with_details(json!({"reason": "already_grafted", "tx": tx, "graft": g, "next": msg!(es: "jig graft … --again, o sigue con lo que falta (jig trunk show)", en: "jig graft … --again, or go on with what is left (jig trunk show)").get()})));
            }
        }
        Ok(if squash || source.from == source.to {
            vec![(source.from, source.to)]
        } else {
            (source.from..=source.to).map(|t| (t, t)).collect()
        })
    }

    /// Merges the steps onto the tip, stopping at the first that clashes.
    fn graft_merge(&self, origin: &Project, steps: &[(u64, u64)]) -> Result<Merged> {
        let (tip, tip_manifest, cfg) = self.tip_state()?;
        let kit = MergeKit::new(&self.store, &cfg)?;
        let mut result = (*tip_manifest).clone();
        let mut trees = Vec::with_capacity(steps.len());
        let mut results = Vec::with_capacity(steps.len());
        let mut clash = None;
        for (from, to) in steps {
            let before = origin.store.manifest(TxId(from - 1))?;
            let after = origin.store.manifest(TxId(*to))?;
            let merged = merge_files(&before, &result, &after, &kit.merger());
            if !merged.conflicts.is_empty() {
                // `mine` is the origin's side and `theirs` the destination's.
                let list = merged
                    .conflicts
                    .into_iter()
                    .map(|c| FileConflict {
                        mine: after.get(&c.path).copied(),
                        theirs: result.get(&c.path).copied(),
                        base: before.get(&c.path).copied(),
                        ..c
                    })
                    .collect();
                clash = Some((*from, list));
                break;
            }
            result = merged.merged;
            trees.push((before, after));
            results.push(result.clone());
        }
        Ok(Merged {
            tip,
            tip_manifest: (*tip_manifest).clone(),
            steps: trees,
            result,
            results,
            clash,
        })
    }

    /// How many of the leading steps of `merged` nothing stops from entering at once: none is held
    /// for a person, and none brings back reverted content the server would test first.
    fn free_steps(&self, merged: &Merged, review: Option<&str>, motive: &str) -> Result<usize> {
        let held = |before: &Manifest, after: &Manifest, changes: &[Change]| {
            self.hold_reasons(before, after, changes, review, motive)
                .map(|reasons| !reasons.is_empty())
        };
        let mut previous = &merged.tip_manifest;
        let mut free = 0;
        for result in &merged.results {
            let mine = diff(previous, result);
            if held(previous, result, &mine)?
                || (self.runs_commands() && !self.reverted_hits(&mine)?.is_empty())
            {
                break;
            }
            previous = result;
            free += 1;
        }
        // What they add up to may be held though none of them is.
        let net = diff(&merged.tip_manifest, previous);
        if free > 1 && held(&merged.tip_manifest, previous, &net)? {
            return Ok(0);
        }
        Ok(free)
    }

    /// Refuses, where there are tests to run, a graft without a folder that brings back content the
    /// verifier reverted: only a folder's `land` can run them on it before it enters.
    fn refuse_reverted(&self, merged: &Merged) -> Result<()> {
        if !self.runs_commands() {
            return Ok(());
        }
        let mut hits = std::collections::BTreeSet::new();
        let mut previous = &merged.tip_manifest;
        for result in &merged.results {
            hits.extend(self.reverted_hits(&diff(previous, result))?);
            previous = result;
        }
        if hits.is_empty() {
            return Ok(());
        }
        let cfg = self.tip_config()?;
        if self.resolved(&cfg).is_none() && cfg.commands.test.is_none() {
            return Ok(());
        }
        let culprits: Vec<String> = hits.iter().map(|t| format!("@{t}")).collect();
        Err(JigError::new(
            ErrorCode::CheckFailed,
            tr!(es: "este injerto vuelve a poner contenido que se revirtió ({}) y sin carpeta no se puede probar: no entra nada", en: "this graft brings back content that was reverted ({}) and without a folder it cannot be tested: nothing lands",
                culprits.join(", ")
            ),
        )
        .with_details(json!({
            "reason": "reverted_content_needs_test",
            "reverted": hits,
            "next": msg!(es: "jig start y, dentro de la carpeta, repite jig graft: allí corren las pruebas", en: "jig start and, inside the folder, run jig graft again: the tests run there").get(),
        })))
    }

    /// The `conflicts` of a clashing graft: the three hashes of each path and the changes of this
    /// trunk, since it and the origin parted, that touched it.
    fn graft_conflicts(&self, origin: &Project, conflicts: &[FileConflict]) -> Vec<Value> {
        let tip = self.store.tip().0;
        let mine = self.store.trunk_meta(self.trunk()).ok();
        let theirs = origin.store.trunk_meta(origin.trunk()).ok();
        let parted = match (&mine, &theirs) {
            // This trunk was born from the origin: everything after its birth.
            (Some(m), _) if m.origin_trunk == origin.trunk() => 2,
            (_, Some(t)) if t.origin_trunk == self.trunk() => t.origin_tx + 1,
            _ => 1,
        };
        let first = parted.max(tip.saturating_sub(RECENT_RECORDS)).max(1);
        let records = if first <= tip {
            self.store.records(first..=tip).unwrap_or_default()
        } else {
            Vec::new()
        };
        conflicts
            .iter()
            .map(|c| {
                let txs: Vec<u64> = records
                    .iter()
                    .filter(|r| r.changes.iter().any(|ch| ch.path == c.path))
                    .map(|r| r.id.0)
                    .collect();
                json!({
                    "path": c.path.as_str(),
                    "base_hash": c.base.map(|e| e.hash),
                    "mine_hash": c.mine.map(|e| e.hash),
                    "theirs_hash": c.theirs.map(|e| e.hash),
                    "txs": txs,
                })
            })
            .collect()
    }

    /// Everything that can refuse what a graft brings, before anything is written: the source filter,
    /// the size of a change, the quota and the mass delete brake. Returns the warnings.
    pub(crate) fn graft_screen(
        &self,
        merged: &Merged,
        allow_mass_delete: bool,
        undo: bool,
    ) -> Result<Vec<Value>> {
        let cfg = self.tip_config()?;
        let settings = cfg.land.clone();
        let mut warnings = Vec::new();
        for (before, after) in &merged.steps {
            // The `[scan]` of the destination; an undo is never refused.
            if !undo {
                warnings.extend(crate::landfilter::secret_gate(
                    self,
                    &cfg,
                    &diff(before, after),
                    &[],
                    &[],
                )?);
            }
            warnings.extend(crate::landfilter::screen(
                &self.store,
                &settings,
                self.widens_filter(),
                &diff(before, after),
            )?);
        }
        let net: Vec<Change> = diff(&merged.tip_manifest, &merged.result);
        self.check_land_size(&merged.tip_manifest, &net)?;
        // Undoing is never refused for lack of quota.
        if !undo {
            self.store.check_new_entries(&net)?;
            if net.iter().any(|c| !matches!(c.op, ChangeOp::Delete(_))) {
                self.check_quota()?;
            }
        }
        crate::land::guard_mass_delete(
            &net,
            merged.tip_manifest.len(),
            &settings,
            allow_mass_delete,
        )?;
        Ok(warnings)
    }

    /// `graft` on the server's own trunks: merge in memory, then enter through the queue.
    fn graft_trunk(
        &self,
        origin: &Project,
        source: &Source,
        steps: &[(u64, u64)],
        req: &GraftRequest<'_>,
        who: &GraftWho,
    ) -> Result<Value> {
        let label = |t: u64| trunk::label(&source.trunk, t);
        for _ in 0..MOVED_RETRIES {
            // The merge writes joined contents: a collection must not take them before they enter.
            let gate = self.ext.gate.enter();
            let merged = self.graft_merge(origin, steps)?;
            let conflicts = match &merged.clash {
                Some((_, list)) => self.graft_conflicts(origin, list),
                None => Vec::new(),
            };
            let clashes_at = merged.clash.as_ref().map(|(from, _)| label(*from));
            let mut warnings = self.graft_screen(&merged, req.allow_mass_delete, false)?;
            let said = self.graft_texts(req, who)?;
            warnings.extend(said.iter().cloned());
            let net = diff(&merged.tip_manifest, &merged.result);
            let reasons = self.hold_reasons(
                &merged.tip_manifest,
                &merged.result,
                &net,
                req.extras.review.as_deref(),
                req.motive,
            )?;
            if req.dry_run {
                let zones = zone_names(&reasons);
                let nothing = conflicts.is_empty() && net.is_empty();
                let mut answer = json!({
                    "dry_run": true,
                    "landed": false,
                    "clean": conflicts.is_empty(),
                    "tip": merged.tip.0,
                    "trunk": self.trunk(),
                    "from": label(source.from),
                    "to": label(source.to),
                    "clashes_at": clashes_at,
                    "conflicts": conflicts,
                    "warnings": warnings,
                    "zones": zones,
                });
                if nothing {
                    answer["nothing_to_land"] = json!(true);
                }
                return Ok(answer);
            }
            if let Some(at) = clashes_at {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "el injerto de {at} choca con {}: no se guardó nada", en: "the graft of {at} clashes with {}: nothing was saved",
                        self.trunk()
                    ),
                )
                .with_details(json!({
                    "reason": "merge",
                    "tip": merged.tip.0,
                    "trunk": self.trunk(),
                    "clashes_at": at,
                    "conflicts": conflicts,
                    "next": msg!(es: "une los dos lados en tu máquina y entra con land y graft: {source}", en: "merge the two sides on your machine and enter with land and graft: {source}").get(),
                })));
            }
            // A folder's graft never gets here with such content: its `land` tests it first.
            self.refuse_reverted(&merged)?;
            self.store.sync_blobs()?;
            if !reasons.is_empty() && steps.len() > 1 {
                return Err(JigError::invalid(
                    msg!(es: "este rango espera la aprobación de una persona (por zona o porque pediste revisión): injértalo como un solo cambio con squash", en: "this range waits for a person’s approval (by zone or because you asked for review): graft it as a single change with squash").get(),
                )
                .with_details(json!({"reason": "needs_squash", "reasons": reasons})));
            }
            if !reasons.is_empty() {
                return self.graft_hold(source, steps[0], req, who, &merged, &net, reasons, &said);
            }
            let trees: Vec<&Manifest> = merged
                .steps
                .iter()
                .flat_map(|(before, after)| [before, after])
                .collect();
            let _pinned = self.pin_trees(&trees)?;
            drop(gate);
            match self.graft_submit(source, steps, req, who, &merged, &said)? {
                Some(response) => return Ok(response),
                // The destination moved and now clashes: merge again to say where.
                None => continue,
            }
        }
        Err(crate::util::busy(
            msg!(es: "el destino avanzó demasiado rápido; vuelve a intentar el injerto", en: "the destination moved too fast; try the graft again").get(),
        ))
    }

    /// What the `[scan]` of the destination says of the reason, task and notes a graft writes, as
    /// `land` asks it of its own: the refusal, or the warnings.
    fn graft_texts(&self, req: &GraftRequest<'_>, who: &GraftWho) -> Result<Vec<Value>> {
        let texts = [
            ("motivo", req.motive),
            ("tarea", who.task.as_str()),
            ("notas", req.extras.notes.as_deref().unwrap_or("")),
        ];
        let people: Vec<&str> = [who.author.human.as_deref()]
            .into_iter()
            .chain([who.author.responsible.as_ref().map(|r| r.id.as_str())])
            .flatten()
            .collect();
        let mut said =
            crate::landfilter::secret_gate(self, &self.tip_config()?, &[], &texts, &people)?;
        // The private list is of the person at this machine: asked where a folder says who works.
        if !who.folder.is_empty() {
            let words = crate::landfilter::private_words(&self.home);
            said.extend(crate::landfilter::private_gate(self, &words, &[], &texts)?);
        }
        Ok(said)
    }
    // The suffix is stored with the change and read back: always the same words.
    // lang:end

    fn graft_motive(source: &Source, motive: &str, from: u64, to: u64) -> String {
        let label = |t: u64| trunk::label(&source.trunk, t);
        if from == to {
            format!("{motive} (injerto de {})", label(from))
        } else {
            format!("{motive} (injerto de {}..{})", label(from), label(to))
        }
    }
    // lang:begin

    fn graft_dossier(
        &self,
        source: &Source,
        (from, to): (u64, u64),
        req: &GraftRequest<'_>,
    ) -> Result<Dossier> {
        let mut d = self.prepare_dossier(&req.extras)?;
        d.graft = Some(Graft {
            trunk: source.trunk.clone(),
            from,
            to,
            squash: req.squash && from != to,
            exact: true,
        });
        if let Some(by) = &req.extras.merged_by {
            d.evidence.get_or_insert_with(Default::default).merged_by = Some(by.clone());
        }
        Ok(d)
    }

    /// A graft that a zone holds: kept as an approval against the tip it was merged onto.
    #[allow(clippy::too_many_arguments)]
    fn graft_hold(
        &self,
        source: &Source,
        step: (u64, u64),
        req: &GraftRequest<'_>,
        who: &GraftWho,
        merged: &Merged,
        net: &[Change],
        reasons: Vec<Value>,
        said: &[Value],
    ) -> Result<Value> {
        let motive = Self::graft_motive(source, req.motive, step.0, step.1);
        let mut dossier = self.graft_dossier(source, step, req)?;
        let seen = crate::landfilter::secret_gate(
            self,
            &self.tip_config()?,
            &diff(&merged.tip_manifest, &merged.result),
            &[],
            &[],
        )?;
        crate::landfilter::note_warnings(&mut dossier, &seen);
        crate::landfilter::note_warnings(&mut dossier, said);
        let base = self.store.put_manifest(&merged.tip_manifest)?;
        let photo = self.store.put_manifest(&merged.result)?;
        self.store.sync_blobs()?;
        let a = self.open_approval(NewApproval {
            request_id: req.request_id,
            folder: &who.folder,
            agent: Some(&who.author.agent),
            model: who.author.model.as_deref(),
            author: req.extras.author.as_deref(),
            responsible: who.author.responsible.clone(),
            task: &who.task,
            motive: &motive,
            base_tx: merged.tip.0,
            base,
            photo,
            reasons,
            mine: net,
            expect: &[],
            dossier: &dossier,
            task_started_ms: None,
        })?;
        let mut response = change_rows_of(&a);
        response["landed"] = json!(false);
        response["pending"] = json!(true);
        response["released"] = json!(true);
        response["trunk"] = json!(self.trunk());
        Ok(response)
    }

    /// Enters the steps through the queue. `None`: the destination moved and they now clash.
    fn graft_submit(
        &self,
        source: &Source,
        steps: &[(u64, u64)],
        req: &GraftRequest<'_>,
        who: &GraftWho,
        merged: &Merged,
        said: &[Value],
    ) -> Result<Option<Value>> {
        let group = (steps.len() > 1).then(crate::batch::next_group);
        let cfg = self.tip_config()?;
        let mut warnings = said.to_vec();
        let mut jobs = Vec::with_capacity(steps.len());
        for (&(from, to), (before, after)) in steps.iter().zip(&merged.steps) {
            let (reply, inbox) = channel();
            let seen = crate::landfilter::secret_gate(self, &cfg, &diff(before, after), &[], &[])?;
            let mut dossier = self.graft_dossier(source, (from, to), req)?;
            crate::landfilter::note_warnings(&mut dossier, &seen);
            crate::landfilter::note_warnings(&mut dossier, said);
            warnings.extend(seen);
            jobs.push((
                Job {
                    request_id: if steps.len() == 1 {
                        req.request_id.to_string()
                    } else {
                        format!("{}-g{from}", req.request_id)
                    },
                    folder: who.folder.clone(),
                    photo_hash: self.store.put_manifest(after)?,
                    base: Arc::new(before.clone()),
                    photo: Arc::new(after.clone()),
                    base_tx: merged.tip.0,
                    mine: diff(before, after).into_iter().map(|c| c.path).collect(),
                    expect: Vec::new(),
                    motive: Self::graft_motive(source, req.motive, from, to),
                    task: who.task.clone(),
                    author: who.author.clone(),
                    approved_by: None,
                    dossier,
                    group,
                    judge_exact: true,
                    writer: crate::writer::Writer::current(),
                    lang: jig_types::lang::current(),
                    enqueued: Instant::now(),
                    reply,
                },
                inbox,
            ));
        }
        self.store.sync_blobs()?;
        let outcomes = match group {
            Some(_) => self.submit_group(jobs),
            None => jobs
                .into_iter()
                .map(|(job, inbox)| self.submit(job, &inbox))
                .collect(),
        };
        let mut landed = Vec::new();
        let mut failure: Option<JigError> = None;
        for outcome in outcomes {
            match outcome {
                Ok(Outcome::Landed(l)) => landed.push(l.response),
                Ok(Outcome::Empty) => {}
                // The culprit's error says more than the «try again» of the rest of its group.
                Err(e) => {
                    if failure.as_ref().is_none_or(|f| f.code == ErrorCode::Busy) {
                        failure = Some(e);
                    }
                }
            }
        }
        if let Some(e) = failure {
            if e.code == ErrorCode::Conflict && e.details["reason"] == "file_conflict" {
                return Ok(None);
            }
            return Err(e);
        }
        let label = |t: u64| trunk::label(&source.trunk, t);
        let mut response = json!({
            "landed": !landed.is_empty(),
            "trunk": self.trunk(),
            "from": label(source.from),
            "to": label(source.to),
            "exact": landed.iter().all(|r| r["graft"]["exact"] == true),
            "grafted": landed.iter().map(|r| json!({
                "tx": r["tx"],
                "from": r["graft"]["from"].as_u64().map(label),
                "to": r["graft"]["to"].as_u64().map(label),
                "squash": r["graft"]["squash"],
                "graft": r["graft"],
            })).collect::<Vec<_>>(),
        });
        if let Some(list) = response["grafted"].as_array_mut() {
            for (item, step) in list.iter_mut().zip(&landed) {
                crate::batch::carry_check(item, std::slice::from_ref(step));
            }
        }
        crate::batch::carry_check(&mut response, &landed);
        if !warnings.is_empty() {
            response["warnings"] = Value::Array(warnings);
        }
        match landed.last() {
            Some(last) => {
                response["tx"] = last["tx"].clone();
                response["manifest"] = last["manifest"].clone();
            }
            None => {
                response["nothing_to_land"] = json!(true);
                response["already_in_trunk"] = json!(true);
            }
        }
        Ok(Some(response))
    }
}

struct GraftRequest<'a> {
    request_id: &'a str,
    motive: &'a str,
    squash: bool,
    again: bool,
    allow_mass_delete: bool,
    dry_run: bool,
    /// Notes, links and the delegated author, as `land` reads them.
    extras: crate::dossier::LandExtras,
}

/// What the merge of one step settled.
enum Step {
    /// Entered as `@tx`.
    Landed(Value),
    /// Marks written; the folder waits for `resolve` and `land`.
    Marked(Value),
}

impl FolderCtx<'_> {
    fn graft(
        &mut self,
        origin: &Arc<Project>,
        source: &Source,
        steps: &[(u64, u64)],
        req: &GraftRequest<'_>,
    ) -> Result<Value> {
        self.require_busy()?;
        let who = GraftWho {
            folder: self.card.id.clone(),
            task: self.card.task.clone().unwrap_or_default(),
            author: Author {
                agent: self.card.agent.clone().unwrap_or_else(|| "agent".into()),
                model: self.card.model.clone(),
                human: req
                    .extras
                    .author
                    .clone()
                    .or_else(|| self.card.human.clone()),
                responsible: self.card.responsible.clone(),
            },
        };
        if req.dry_run {
            return self.p.graft_trunk(origin, source, steps, req, &who);
        }
        if req.extras.review.is_some() && steps.len() > 1 {
            return Err(JigError::invalid(
                msg!(es: "para pedir revisión, injerta el rango como un solo cambio con squash", en: "to ask for review, graft the range as a single change with squash").get(),
            )
            .with_details(json!({"reason": "needs_squash"})));
        }
        let photo = self.photo("graft")?;
        let base = self.base()?;
        if draft(&base, &photo.manifest).is_empty() {
            // A graft in progress is a draft: without one the mark is left over from a graft that
            // already entered (or was undone).
            self.card.graft = None;
        } else {
            if let Some(g) = &self.card.graft {
                return Err(JigError::invalid(tr!(es: "esta carpeta tiene un injerto a medias ({}): cierra sus choques (jig resolve <ruta>) y jig land, o abandónalo con jig release y vuelve con una carpeta limpia", en: "this folder has a half-done graft ({}): close its clashes (jig resolve <path>) and jig land, or drop it with jig release and come back with a clean folder",
                    trunk::label(&g.trunk, g.from)
                ))
                .with_details(json!({"reason": "graft_in_progress"})).with_next(msg!(es: "jig resolve <ruta>", en: "jig resolve <path>").get()));
            }
            return Err(JigError::invalid(
                msg!(es: "un injerto no se mezcla con otro trabajo: esta carpeta ya tiene un borrador; entra o suelta eso y vuelve con una carpeta limpia", en: "a graft does not mix with other work: this folder already has a draft; land or release that and come back with a clean folder").get(),
            )
            .with_details(json!({"reason": "draft_not_empty"})));
        }
        // The folder must hold the destination's tip: the graft is merged onto it and lands over it.
        let snap = self.p.tip_state()?;
        if self.card.base_tx != snap.0.0 {
            self.sync_at("graft", &snap)?;
        }
        // The leading steps nothing stops enter at once, as without a folder: a `jigd` killed
        // midway keeps none of them. Marks, held changes and re-entering reverted content stay
        // with the folder's `land`.
        let merged = self.p.graft_merge(origin, steps)?;
        let free = self
            .p
            .free_steps(&merged, req.extras.review.as_deref(), req.motive)?;
        if free == steps.len() {
            let response = self.p.graft_trunk(origin, source, steps, req, &who)?;
            let tip = self.p.tip_state()?;
            self.sync_at("graft", &tip)?;
            return Ok(with_next(response, &source.trunk));
        }
        let mut grafted = Vec::new();
        let mut entered = 0;
        if free > 1 {
            let first = Source {
                to: steps[free - 1].1,
                ..source.clone()
            };
            let response = self
                .p
                .graft_trunk(origin, &first, &steps[..free], req, &who)?;
            grafted = response["grafted"].as_array().cloned().unwrap_or_default();
            let tip = self.p.tip_state()?;
            self.sync_at("graft", &tip)?;
            entered = free;
        }
        for (i, (from, to)) in steps.iter().enumerate().skip(entered) {
            let step_id = if steps.len() == 1 {
                req.request_id.to_string()
            } else {
                format!("{}-g{from}", req.request_id)
            };
            match self.graft_step(origin, source, *from, *to, req, &step_id)? {
                // Held for a person: nothing entered, and the folder is already free.
                Step::Landed(mut v) if v["pending"] == true => {
                    v["grafted"] = json!(grafted);
                    v["trunk"] = json!(self.p.trunk());
                    return Ok(v);
                }
                Step::Landed(v) => grafted.push(v),
                Step::Marked(mut v) => {
                    v["grafted"] = json!(grafted);
                    v["remaining"] = if i + 1 < steps.len() {
                        json!(format!(
                            "{}..{}",
                            trunk::label(&source.trunk, steps[i + 1].0),
                            trunk::label(&source.trunk, source.to)
                        ))
                    } else {
                        Value::Null
                    };
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        msg!(es: "el injerto choca con lo que ya hay en el destino: la carpeta tiene los tramos marcados", en: "the graft clashes with what is already in the destination: the folder has the marked sections").get(),
                    )
                    .with_details(v));
                }
            }
        }
        let last = grafted.last().cloned().unwrap_or(Value::Null);
        let mut response = json!({
            "landed": true,
            "tx": last["tx"],
            "trunk": self.p.trunk(),
            "grafted": grafted,
            "from": trunk::label(&source.trunk, source.from),
            "to": trunk::label(&source.trunk, source.to),
            "exact": grafted.iter().all(|g| g["graft"]["exact"] == true),
            "next": tr!(es: "jig trunk show {} dice qué falta por injertar; jig release si terminaste", en: "jig trunk show {} says what is left to graft; jig release if you are done",
                source.trunk
            ),
        });
        crate::batch::carry_check(&mut response, &grafted);
        Ok(response)
    }

    fn graft_step(
        &mut self,
        origin: &Arc<Project>,
        source: &Source,
        from: u64,
        to: u64,
        req: &GraftRequest<'_>,
        step_id: &str,
    ) -> Result<Step> {
        let photo = self.photo("graft")?;
        let before = origin.store.manifest(TxId(from - 1))?;
        let after = origin.store.manifest(TxId(to))?;
        let (_, _, cfg) = self.p.tip_state()?;
        let kit = MergeKit::new(&self.p.store, &cfg)?;
        let merged = merge_files(&before, &photo.manifest, &after, &kit.merger());
        // What a clean graft is: every path the origin changed ended as the origin has it, and nothing
        // else moved.
        let exact = merged.conflicts.is_empty()
            && merged.joined.is_empty()
            && exactly_the_change(&before, &after, &photo.manifest, &merged.merged);
        let label = |t: u64| trunk::label(&source.trunk, t);
        let record = Graft {
            trunk: source.trunk.clone(),
            from,
            to,
            squash: req.squash && from != to,
            exact,
        };
        if merged.conflicts.is_empty() {
            self.p.store.sync_blobs()?;
            if merged.merged != photo.manifest {
                let base = self.base()?;
                self.rebase_apply_noting(
                    &photo.manifest,
                    &merged.merged,
                    &base,
                    TxId(self.card.base_tx),
                    None,
                    Some(record.clone()),
                )?;
            }
            self.card.graft = Some(record.clone());
            self.save()?;
            let motive = Project::graft_motive(source, req.motive, from, to);
            let extras = crate::dossier::LandExtras {
                graft: Some(record.clone()),
                author: req.extras.author.clone(),
                merged_by: req.extras.merged_by.clone(),
                notes: req.extras.notes.clone(),
                links: req.extras.links.clone(),
                review: req.extras.review.clone(),
                ..Default::default()
            };
            self.p.dossier.set_extras(&self.card.id, extras);
            let landed = self.land_with_resolver(step_id, &motive, req.allow_mass_delete, false);
            self.p.dossier.clear_extras(&self.card.id);
            self.card.graft = None;
            self.save()?;
            let mut landed = landed?;
            landed["graft"] = json!(record);
            return Ok(Step::Landed(landed));
        }
        // Clashes: mark what can be marked, refuse what cannot (binary files, a file and a directory).
        let mut write = merged.merged.clone();
        let mut marked: Vec<MarkedFile> = Vec::new();
        let mut unmarkable = Vec::new();
        let mut list = Vec::new();
        for c in &merged.conflicts {
            let text_markable = c
                .detail
                .as_ref()
                .is_some_and(|d| d.rule == "lines" && !d.hunks.is_empty() && d.fallback.is_none());
            let sides = c.mine.zip(c.theirs).filter(|(m, t)| {
                matches!(m.kind, EntryKind::File { .. })
                    && matches!(t.kind, EntryKind::File { .. })
                    && m.size.max(t.size) <= DEFAULT_MAX_BYTES
            });
            let read = |e: Option<jig_types::Entry>| -> Option<Vec<u8>> {
                match e {
                    Some(e) => self.p.store.read(&e.hash).ok(),
                    None => Some(Vec::new()),
                }
            };
            let text = match (text_markable, sides) {
                (true, Some((m, t))) => read(c.base)
                    .zip(read(Some(m)))
                    .zip(read(Some(t)))
                    .filter(|((b, m), t)| {
                        !crate::conflict_marks::looks_binary(b)
                            && !crate::conflict_marks::looks_binary(m)
                            && !crate::conflict_marks::looks_binary(t)
                    })
                    .and_then(|((b, m), t)| merge3_lines_marked(&b, &m, &t)),
                _ => None,
            };
            match (text, sides) {
                (Some(text), Some((m, t))) => {
                    let hash = self.p.store.put_bytes(&text)?;
                    write.entries.insert(
                        c.path.clone(),
                        jig_types::Entry {
                            hash,
                            size: text.len() as u64,
                            ..m
                        },
                    );
                    // The marks are written against the destination's own entry: the trunk of this
                    // folder is the one that does not move, and `resolve` takes it as the new base.
                    marked.push(MarkedFile {
                        path: c.path.as_str().to_string(),
                        theirs: Some(m.hash),
                    });
                    list.push(
                        json!({"path": c.path.as_str(), "marks": "marked", "theirs_hash": t.hash}),
                    );
                }
                _ => unmarkable.push(c.path.as_str().to_string()),
            }
        }
        if !unmarkable.is_empty() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el injerto de {} choca en archivos que no se pueden marcar ({}): no se tocó nada", en: "the graft of {} clashes in files that cannot be marked ({}): nothing was touched",
                    label(from),
                    unmarkable.join(", ")
                ),
            )
            .with_details(json!({"reason": "graft_unmarkable", "paths": unmarkable, "next": msg!(es: "edita esos archivos en esta carpeta a mano y jig land \"motivo\" --follows … (o no injertes ese cambio)", en: "edit those files in this folder by hand and jig land \"reason\" --follows … (or do not graft that change)").get()})));
        }
        self.p.store.sync_blobs()?;
        let base = self.base()?;
        let graft = Graft {
            exact: false,
            ..record
        };
        let tx = TxId(self.card.base_tx);
        self.rebase_apply_noting(
            &photo.manifest,
            &write,
            &base,
            tx,
            Some(marked),
            Some(graft),
        )?;
        crate::util::crash_point("marks_written");
        Ok(Step::Marked(json!({
            "reason": "graft_conflict",
            "folder": self.card.id,
            "from": label(from),
            "to": label(to),
            "conflicts": list,
            "next": msg!(es: "edita cada tramo marcado (<<<<<<< mine … >>>>>>> theirs), cierra con jig resolve <ruta> y entra con jig land \"por qué\"; el injerto queda registrado", en: "edit each marked section (<<<<<<< mine … >>>>>>> theirs), finish with jig resolve <path> and land with jig land \"why\"; the graft is recorded").get(),
        })))
    }
}

/// What the folder's graft adds to the answer of one without a folder.
fn with_next(mut response: Value, origin: &str) -> Value {
    response["next"] = json!(
        tr!(es: "jig trunk show {origin} dice qué falta por injertar; jig release si terminaste", en: "jig trunk show {origin} says what is left to graft; jig release if you are done"
        )
    );
    response
}

/// Whether `result` is `tip` with exactly the change `before → after` applied: every path the change
/// touches holds `after`'s entry and every other path is as in `tip`.
pub(crate) fn exactly_the_change(
    before: &Manifest,
    after: &Manifest,
    tip: &Manifest,
    result: &Manifest,
) -> bool {
    let mut expected = tip.entries.clone();
    for (path, b, t) in changed(before, after) {
        match t {
            Some(e) => expected.insert(path.clone(), e),
            None => expected.remove(&path),
        };
        let _ = b;
    }
    expected == result.entries
}

/// The paths whose entry differs between two manifests: `(path, before, after)`.
fn changed(
    before: &Manifest,
    after: &Manifest,
) -> Vec<(RelPath, Option<jig_types::Entry>, Option<jig_types::Entry>)> {
    let mut out = Vec::new();
    for (p, e) in &before.entries {
        match after.entries.get(p) {
            Some(a) if a == e => {}
            other => out.push((p.clone(), Some(*e), other.copied())),
        }
    }
    for (p, e) in &after.entries {
        if !before.entries.contains_key(p) {
            out.push((p.clone(), None, Some(*e)));
        }
    }
    out
}
// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_name_a_trunk_and_one_or_many_changes() {
        let s = Source::parse("v1@12").unwrap();
        assert_eq!((s.trunk.as_str(), s.from, s.to), ("v1", 12, 12));
        let s = Source::parse("v1@10..v1@20").unwrap();
        assert_eq!((s.from, s.to), (10, 20));
        let s = Source::parse("propuesta/ana-1@2..5").unwrap();
        assert_eq!((s.trunk.as_str(), s.from, s.to), ("propuesta/ana-1", 2, 5));
        for bad in ["12", "@12", "v1@x", "v1@0", "v1@5..v1@2", "v1@1..v2@3", ""] {
            assert!(Source::parse(bad).is_err(), "{bad}");
        }
    }
}

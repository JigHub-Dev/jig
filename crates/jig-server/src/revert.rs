//! `revert`: undo one change of a trunk on top of its tip, without a working folder.
//!
//! It is the merge of the verifier's reversion (`jig_heal::undo_change`: base = the tree `@tx`
//! left, one side = the tree before it, the other = the tip) asked for by a caller, and it enters
//! through the queue of `land`: zones, approvals, `check`, the mass delete brake and the ledger are
//! those of any other change. The record is a `TxKind::Revert`, like the verifier's.

// lang:file

use jig_types::{msg, tr};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Instant;

use jig_core::{FileConflict, diff, merge_files};
use jig_types::{Author, Dossier, ErrorCode, JigError, Manifest, TxId, TxKind, trunk};
use serde_json::{Value, json};

use crate::approval::{NewApproval, change_rows_of};
use crate::batch::{Job, Outcome};
use crate::graft::{Merged, zone_names};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::rulemerge::MergeKit;
use crate::server::{Server, land_extras, tx_arg};
use crate::util::{Args, Result, op_name};

/// How many times the undo is merged again when the trunk moves under it.
const MOVED_RETRIES: usize = 5;

struct RevertRequest<'a> {
    request_id: &'a str,
    of: TxId,
    motive: String,
    task: String,
    author: Author,
    allow_mass_delete: bool,
    dry_run: bool,
    extras: crate::dossier::LandExtras,
}

impl Server {
    /// `revert(project, tx, motive, task?, author?, notes?, links?, allow_mass_delete?, dry_run?)`.
    pub(crate) fn revert_op(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let dry_run = args.flag("dry_run");
        let motive = args.opt_str("motive")?.unwrap_or("").trim().to_string();
        if motive.is_empty() && !dry_run {
            return Err(JigError::invalid(
                msg!(es: "el motivo de la reversión no puede estar vacío", en: "the revert reason cannot be empty").get(),
            ));
        }
        let of = tx_arg(args)?
            .filter(|n| *n > 0)
            .ok_or_else(|| JigError::invalid(msg!(es: "'tx' es el @N del cambio que se revierte", en: "'tx' is the @N of the change to revert").get()))?;
        // A retry answers what the first try did, even if the trunk closed meanwhile.
        if let Some(entry) = ledger::lookup(&self.home, request_id)?
            && entry.op == "revert"
        {
            return Ok(entry.response);
        }
        project.ensure_open()?;
        let extras = land_extras(args, false)?;
        if extras.review.is_some() {
            return Err(JigError::invalid(
                msg!(es: "revert no pide revisión: 'review' va con land y graft", en: "revert does not ask for review: 'review' goes with land and graft").get(),
            ));
        }
        let responsible = crate::caller::responsible_of(args)?;
        if responsible.is_none() && project.tip_config()?.project.require_responsible {
            return Err(JigError::forbidden(
                msg!(es: "este proyecto exige un responsable del agente ([project] require_responsible) y esta identidad no lo tiene", en: "this project requires someone responsible for the agent ([project] require_responsible) and this identity has none").get(),
                "responsible",
                msg!(es: "declara JIG_RESPONSIBLE=<id> (o --responsible <id>), o entra con un token que lleve la reclamación responsible", en: "set JIG_RESPONSIBLE=<id> (or --responsible <id>), or land with a token that carries the responsible claim").get(),
            ));
        }
        let req = RevertRequest {
            request_id,
            of: TxId(of),
            motive: format!("{motive} (revierte @{of})"),
            task: args.opt_str("task")?.unwrap_or("revertir").to_string(),
            author: Author {
                agent: args.opt_str("agent")?.unwrap_or("agent").to_string(),
                model: args.opt_str("model")?.map(str::to_string),
                human: extras
                    .author
                    .clone()
                    .or_else(|| args.opt_str("human").ok().flatten().map(str::to_string)),
                responsible,
            },
            allow_mass_delete: args.flag("allow_mass_delete"),
            dry_run,
            extras,
        };
        let mut response = project.revert_trunk(&req)?;
        if !req.dry_run && (response["landed"] == true || response["pending"] == true) {
            // Who decided: the person the transport authenticated, if any.
            let person = args.opt_str("person")?;
            response["human_verified"] = json!(person.is_some());
            project.note_manual_revert(
                of,
                response["tx"].as_u64(),
                &req.author.agent,
                person,
                &req.motive,
            );
        }
        if !req.dry_run && !request_id.is_empty() {
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: "revert".into(),
                    response: response.clone(),
                    check: None,
                },
                true,
            )?;
        }
        Ok(response)
    }
}

impl Project {
    /// The tree `@of` left and the one before it, after what can be refused up front.
    fn revert_sides(&self, of: TxId) -> Result<(Manifest, Manifest)> {
        let tip = self.store.tip();
        if of > tip {
            return Err(JigError::not_found(
                tr!(es: "@{} no existe: el tronco {} llega a @{}", en: "@{} does not exist: trunk {} goes up to @{}",
                    of.0,
                    self.trunk(),
                    tip.0
                ),
            ));
        }
        if matches!(self.store.record(of)?.kind, TxKind::Import | TxKind::Origin) {
            return Err(JigError::invalid(
                tr!(es: "@{} es el primer cambio del tronco (importación o nacimiento): no se revierte", en: "@{} is the first change of the trunk (import or birth): it cannot be reverted",
                    of.0
                ),
            ));
        }
        Ok((
            self.store.manifest(TxId(of.0 - 1))?,
            self.store.manifest(of)?,
        ))
    }

    /// What a preview shows: the change, its files, and the later changes of those same files.
    fn revert_overview(&self, of: TxId, tip: TxId) -> Result<(Value, Vec<Value>, Vec<Value>)> {
        let record = self.store.record(of)?;
        let files: Vec<Value> = record
            .changes
            .iter()
            .map(|c| json!({"path": c.path.as_str(), "op": op_name(&c.op)}))
            .collect();
        let mut later = Vec::new();
        for r in self.store.records(of.0 + 1..=tip.0)? {
            let paths: Vec<&str> = r
                .changes
                .iter()
                .filter(|c| record.changes.iter().any(|own| own.path == c.path))
                .map(|c| c.path.as_str())
                .collect();
            if !paths.is_empty() {
                later.push(
                    json!({"tx": r.id.0, "agent": r.author.agent, "motive": r.motive,
                    "task": r.task, "paths": paths}),
                );
            }
        }
        let change = json!({"tx": of.0, "agent": record.author.agent, "motive": record.motive,
            "task": record.task, "time_ms": record.time_unix_ms});
        Ok((change, files, later))
    }

    /// The `conflicts` of a clashing revert, shaped like those of `land` and `graft`: `base` is what
    /// `@of` left, `mine` what it was before and `theirs` the tip; `txs`, the later changes of the path.
    fn revert_conflicts(&self, of: TxId, merged: &Merged, list: &[FileConflict]) -> Vec<Value> {
        let records = self
            .store
            .records(of.0 + 1..=merged.tip.0)
            .unwrap_or_default();
        // The step is `@of -> before it`.
        let (base, mine) = &merged.steps[0];
        list.iter()
            .map(|c| {
                let hash = |m: &Manifest| m.get(&c.path).map(|e| e.hash);
                let txs: Vec<u64> = records
                    .iter()
                    .filter(|r| r.changes.iter().any(|ch| ch.path == c.path))
                    .map(|r| r.id.0)
                    .collect();
                json!({
                    "path": c.path.as_str(),
                    "base_hash": hash(base),
                    "mine_hash": hash(mine),
                    "theirs_hash": hash(&merged.tip_manifest),
                    "txs": txs,
                })
            })
            .collect()
    }

    /// Merge in memory, then enter through the queue.
    fn revert_trunk(&self, req: &RevertRequest<'_>) -> Result<Value> {
        let of = req.of;
        for _ in 0..MOVED_RETRIES {
            // The merge writes joined contents: a collection must not take them before they enter.
            let gate = self.ext.gate.enter();
            let (before, after) = self.revert_sides(of)?;
            let (tip, tip_manifest, cfg) = self.tip_state()?;
            let kit = MergeKit::new(&self.store, &cfg)?;
            let result = merge_files(&after, &before, &tip_manifest, &kit.merger());
            let clashes = result.conflicts;
            // The undo is the change `after -> before`, screened like a graft of it.
            let merged = Merged {
                tip,
                tip_manifest: (*tip_manifest).clone(),
                steps: vec![(after, before)],
                results: vec![result.merged.clone()],
                result: result.merged,
                clash: None,
            };
            let conflicts = self.revert_conflicts(of, &merged, &clashes);
            let undo = self.store.reverting_undoes(of)?;
            let warnings = self.graft_screen(&merged, req.allow_mass_delete, undo)?;
            let net = diff(&merged.tip_manifest, &merged.result);
            let reasons = self.approval_reasons(&merged.tip_manifest, &merged.result, &net)?;
            let nothing = conflicts.is_empty() && net.is_empty();
            if req.dry_run {
                let mut answer = json!({
                    "dry_run": true,
                    "landed": false,
                    "clean": conflicts.is_empty(),
                    "tip": tip.0,
                    "trunk": self.trunk(),
                    "reverts": of.0,
                    "conflicts": conflicts,
                    "warnings": warnings,
                    "zones": zone_names(&reasons),
                });
                let (change, files, later) = self.revert_overview(of, tip)?;
                answer["change"] = change;
                answer["files"] = json!(files);
                answer["later"] = json!(later);
                if nothing {
                    answer["nothing_to_land"] = json!(true);
                }
                return Ok(answer);
            }
            if !conflicts.is_empty() {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "revertir {} choca con lo que entró después: no se guardó nada", en: "reverting {} clashes with what landed later: nothing was saved",
                        trunk::label(self.trunk(), of.0)
                    ),
                )
                .with_details(json!({
                    "reason": "merge",
                    "reverts": of.0,
                    "tip": tip.0,
                    "trunk": self.trunk(),
                    "conflicts": conflicts,
                })));
            }
            if nothing {
                return Ok(self.revert_nothing(of));
            }
            // Said here: the queue would answer as to a folder's `land`, and a revert has no folder.
            if !result.regenerate.is_empty()
                && let Some(off) = self.exec_off()
            {
                let paths: Vec<&str> = result.regenerate.iter().map(|r| r.path.as_str()).collect();
                return Err(JigError::new(
                    ErrorCode::Unsupported,
                    crate::rulemerge::revert_by_hand(of.0, &result.regenerate),
                )
                .with_details(json!({"reason": off, "reverts": of.0, "paths": paths})));
            }
            self.store.sync_blobs()?;
            if !reasons.is_empty() {
                return self.revert_hold(req, &merged, &net, reasons);
            }
            let (after, before) = &merged.steps[0];
            let _pinned = self.pin_trees(&[after, before])?;
            drop(gate);
            match self.revert_submit(req, &merged) {
                // The trunk moved and now clashes: merge again to say where.
                Err(e)
                    if e.code == ErrorCode::Conflict && e.details["reason"] == "file_conflict" => {}
                other => return other,
            }
        }
        Err(crate::util::busy(
            msg!(es: "el tronco avanzó demasiado rápido; vuelve a intentar la reversión", en: "the trunk moved too fast; try the revert again").get(),
        ))
    }

    fn revert_nothing(&self, of: TxId) -> Value {
        json!({
            "landed": false,
            "nothing_to_land": true,
            "already_in_trunk": true,
            "trunk": self.trunk(),
            "reverts": of.0,
        })
    }

    /// What the `[scan]` in force says of a revert that brings content back; an undo is never
    /// refused.
    fn revert_gate(
        &self,
        req: &RevertRequest<'_>,
        before: &Manifest,
        after: &Manifest,
    ) -> Result<Vec<Value>> {
        if self.store.reverting_undoes(req.of)? {
            return Ok(Vec::new());
        }
        crate::landfilter::secret_gate(self, &self.tip_config()?, &diff(before, after), &[], &[])
    }

    fn revert_dossier(&self, req: &RevertRequest<'_>) -> Result<Dossier> {
        let mut d = self.prepare_dossier(&req.extras)?;
        d.reverts = Some(req.of);
        if let Some(by) = &req.extras.merged_by {
            d.evidence.get_or_insert_with(Default::default).merged_by = Some(by.clone());
        }
        Ok(d)
    }

    /// A revert that a zone holds: kept as an approval against the tip it was merged onto.
    fn revert_hold(
        &self,
        req: &RevertRequest<'_>,
        merged: &Merged,
        net: &[jig_types::Change],
        reasons: Vec<Value>,
    ) -> Result<Value> {
        let mut dossier = self.revert_dossier(req)?;
        let seen = self.revert_gate(req, &merged.tip_manifest, &merged.result)?;
        crate::landfilter::note_warnings(&mut dossier, &seen);
        let base = self.store.put_manifest(&merged.tip_manifest)?;
        let photo = self.store.put_manifest(&merged.result)?;
        self.store.sync_blobs()?;
        let a = self.open_approval(NewApproval {
            request_id: req.request_id,
            folder: "",
            agent: Some(&req.author.agent),
            model: req.author.model.as_deref(),
            author: req.extras.author.as_deref(),
            responsible: req.author.responsible.clone(),
            task: &req.task,
            motive: &req.motive,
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
        response["reverts"] = json!(req.of.0);
        Ok(response)
    }

    /// Enters the undo through the queue, which merges it again onto whatever the tip is then.
    fn revert_submit(&self, req: &RevertRequest<'_>, merged: &Merged) -> Result<Value> {
        let (after, before) = &merged.steps[0];
        let photo_hash = self.store.put_manifest(before)?;
        let (reply, inbox) = channel();
        let warnings = self.revert_gate(req, after, before)?;
        let mut dossier = self.revert_dossier(req)?;
        crate::landfilter::note_warnings(&mut dossier, &warnings);
        let job = Job {
            request_id: req.request_id.to_string(),
            folder: String::new(),
            photo_hash,
            base: Arc::new(after.clone()),
            photo: Arc::new(before.clone()),
            base_tx: req.of.0,
            mine: diff(after, before).into_iter().map(|c| c.path).collect(),
            expect: Vec::new(),
            motive: req.motive.clone(),
            task: req.task.clone(),
            author: req.author.clone(),
            approved_by: None,
            dossier,
            group: None,
            judge_exact: false,
            writer: crate::writer::Writer::current(),
            lang: jig_types::lang::current(),
            enqueued: Instant::now(),
            reply,
        };
        self.store.sync_blobs()?;
        match self.submit(job, &inbox)? {
            Outcome::Landed(l) => {
                let mut response = json!({
                    "landed": true,
                    "tx": l.response["tx"],
                    "manifest": l.response["manifest"],
                    "changes": l.response["changes"],
                    "trunk": self.trunk(),
                    "reverts": req.of.0,
                });
                crate::batch::carry_check(&mut response, std::slice::from_ref(&l.response));
                if !warnings.is_empty() {
                    response["warnings"] = json!(warnings);
                }
                Ok(response)
            }
            Outcome::Empty => Ok(self.revert_nothing(req.of)),
        }
    }
}

//! P14: agents that share a session. Each sub-agent gets a folder of its own, a sibling of its parent's on disk,
//! made by reflink from the parent's folder; its base is the parent's draft at the moment of the fork, so what it
//! lands is only what it changed itself. The folder, not the environment, is what tells agents apart.

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeSet;

use jig_core::{draft, merge_files};
use jig_scan::clone_tree;
use jig_types::{ErrorCode, JigError, Manifest, TxId};
use serde_json::{Value, json};

use crate::card::{FolderCard, FolderState, Lineage};
use crate::folder_ops::{Assignee, Origin, Reserved, START_ATTEMPTS, is_scratch_notes};
use crate::project::{FolderCtx, Project};
use crate::rulemerge::MergeKit;
use crate::util::{Result, busy, change_summary, now_ms};

/// What a `child start` asks for.
pub struct ChildReq<'a> {
    /// The new agent's path, `session/subagent`.
    pub agent_path: &'a str,
    /// Opaque session hash.
    pub session: Option<&'a str>,
    /// The launcher's agent path, when known.
    pub agent_parent: Option<&'a str>,
    /// What it was asked to do.
    pub subtask: Option<&'a str>,
    /// `Some(true)` for tip, `Some(false)` for draft, `None` for the project's choice.
    pub inherit_tip: Option<bool>,
}

struct Source {
    path: std::path::PathBuf,
    manifest: Manifest,
    base_tx: u64,
}

impl FolderCtx<'_> {
    fn set_lineage(&mut self, parent: &str, req: &ChildReq<'_>, baseline: bool) -> Result<()> {
        self.card.lineage = Lineage {
            parent: Some(parent.to_string()),
            agent_parent: req.agent_parent.map(str::to_string),
            session: req.session.map(str::to_string),
            subtask: req.subtask.map(str::to_string),
            baseline,
            born_tip: Some(self.p.store.tip().0),
        };
        let (_, _, cfg) = self.p.tip_state()?;
        self.write_env_files(&cfg)?;
        self.save()
    }

    /// A reused folder takes the parent's draft as its base.
    fn fork_reuse(&mut self, src: &Source) -> Result<()> {
        let path = self.path();
        std::fs::create_dir_all(&path)?;
        let photo = self.photo("start")?;
        let (_, tip_manifest, cfg) = self.p.tip_state()?;
        self.rebase_apply(
            &photo.manifest,
            &src.manifest,
            &src.manifest,
            TxId(src.base_tx),
        )?;
        self.assign();
        self.write_env_files(&cfg)?;
        self.write_ignore(&cfg, &tip_manifest)?;
        self.install_kit(&cfg, &tip_manifest);
        self.save()
    }

    /// A new folder is a reflink clone of the parent's (without its `.jig`), then made equal to the parent's
    /// photo, with that photo as its base.
    fn populate_from(&mut self, src: &Source) -> Result<()> {
        let before = jig_fs::clone_totals();
        let (_, tip_manifest, cfg) = self.p.tip_state()?;
        let path = self.path();
        clone_tree(&src.path, &path, &[])?;
        // The parent's own `.jig` (env, marker, kit list) is regenerated for this folder.
        let _ = std::fs::remove_dir_all(path.join(".jig"));
        self.write_env_files(&cfg)?;
        if let Some(cmd) = &cfg.commands.relocate
            && self.p.runs_commands()
        {
            let out = self.run(cmd, &cfg, Some(cfg.relocate_timeout()))?;
            if !out.success() {
                return Err(JigError::new(
                    ErrorCode::Busy,
                    msg!(
                        es: "relocate falló al preparar la carpeta del subagente",
                        en: "relocate failed while preparing the subagent's folder"
                    )
                    .get(),
                ));
            }
        }
        let photo = self.photo("start")?;
        self.rebase_apply(
            &photo.manifest,
            &src.manifest,
            &src.manifest,
            TxId(src.base_tx),
        )?;
        self.assign();
        self.write_ignore(&cfg, &tip_manifest)?;
        self.install_kit(&cfg, &tip_manifest);
        let made = jig_fs::clone_totals();
        let mode = jig_fs::CloneStats {
            cloned: made.cloned.saturating_sub(before.cloned),
            copied: made.copied.saturating_sub(before.copied),
        }
        .mode();
        self.card.clone_mode = (mode != "none").then(|| mode.to_string());
        self.save()
    }

    /// The report of a child folder.
    fn child_report(&self, origin: Origin) -> Result<Value> {
        let mut report = self.start_report(origin)?;
        let l = &self.card.lineage;
        report["agent"] = json!(self.card.agent);
        report["parent_folder"] = json!(l.parent);
        report["agent_parent"] = json!(l.agent_parent);
        report["session"] = json!(l.session);
        report["subtask"] = json!(l.subtask);
        report["baseline"] = json!(l.baseline);
        Ok(report)
    }
}

impl Project {
    /// `child start`: the folder of one sub-agent. Idempotent: the same agent path and task get the same folder.
    pub fn child_start(
        &self,
        parent: &str,
        caller: Option<&str>,
        req: &ChildReq<'_>,
    ) -> Result<Value> {
        if req.agent_path.trim().is_empty() {
            return Err(JigError::invalid(
                msg!(es: "falta la ruta del agente", en: "the agent path is missing").get(),
            ));
        }
        let (task, model, human, responsible, src, tip_default) =
            self.with_folder(parent, |ctx| {
                ctx.check_owner(caller)?;
                ctx.require_busy()?;
                let photo = ctx.photo("child")?;
                let (_, _, cfg) = self.tip_state()?;
                Ok((
                    ctx.card.task.clone().unwrap_or_default(),
                    ctx.card.model.clone(),
                    ctx.card.human.clone(),
                    ctx.card.responsible.clone(),
                    Source {
                        path: ctx.path(),
                        manifest: photo.manifest.clone(),
                        base_tx: ctx.card.base_tx,
                    },
                    cfg.subagents.inherit_tip(),
                ))
            })?;
        let tip = req.inherit_tip.unwrap_or(tip_default);
        let who = Assignee {
            for_request: false,
            task: &task,
            agent: req.agent_path,
            explicit: true,
            model: model.as_deref(),
            human: human.as_deref(),
            responsible: responsible.as_ref(),
        };
        for _ in 0..START_ATTEMPTS {
            match self.reserve(&who)? {
                Reserved::Existing(id) => {
                    match self.with_folder(&id, |ctx| ctx.child_report(Origin::Existing)) {
                        Ok(report) => return Ok(report),
                        Err(e) if e.code == ErrorCode::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
                Reserved::Reused(id) => {
                    let done = self.with_folder(&id, |ctx| {
                        if tip {
                            ctx.reset_for()?;
                        } else {
                            ctx.fork_reuse(&src)?;
                        }
                        ctx.set_lineage(parent, req, !tip)?;
                        ctx.child_report(Origin::Reused)
                    });
                    if done.is_err() {
                        let _ = self.with_folder(&id, |ctx| {
                            if ctx.card.state == FolderState::Assigning {
                                ctx.card.free();
                                ctx.save()?;
                            }
                            Ok(())
                        });
                    }
                    return self.child_created(parent, req, done);
                }
                Reserved::Created(id, path) => {
                    let done = self.with_folder(&id, |ctx| {
                        if tip {
                            ctx.populate()?;
                        } else {
                            ctx.populate_from(&src)?;
                        }
                        ctx.set_lineage(parent, req, !tip)?;
                        ctx.child_report(Origin::Created)
                    });
                    if done.is_err() {
                        let _ = std::fs::remove_dir_all(&path);
                        let _ = std::fs::remove_file(self.cards_dir().join(format!("{id}.json")));
                    }
                    return self.child_created(parent, req, done);
                }
            }
        }
        Err(busy(
            msg!(
                es: "no se pudo reservar una carpeta para el subagente; vuelve a intentar",
                en: "could not reserve a folder for the subagent; try again"
            )
            .get(),
        ))
    }

    fn child_created(
        &self,
        parent: &str,
        req: &ChildReq<'_>,
        done: Result<Value>,
    ) -> Result<Value> {
        let report = done?;
        self.emit(
            "child_started",
            json!({
                "folder": report["folder"], "parent_folder": parent, "agent": req.agent_path,
                "agent_parent": req.agent_parent, "session": req.session, "subtask": req.subtask,
                "task": report["task"], "started_ms": now_ms(),
            }),
        );
        Ok(report)
    }

    /// `child find`: the busy folder of this agent path, with the size of its draft; `folder: null` when none.
    pub fn child_find(&self, agent_path: &str) -> Result<Value> {
        let cards = self.list_cards()?;
        let Some(card) = cards.iter().find(|c| {
            c.state == FolderState::Busy
                && c.agent_explicit
                && c.agent.as_deref() == Some(agent_path)
        }) else {
            return Ok(json!({"folder": null, "agent": agent_path}));
        };
        // A fresh scan: the count must say what the agent did, not what the last photo saw. No photo is
        // recorded: this is a read, and a token that only reads may ask it.
        self.with_folder(&card.id, |ctx| {
            let now = ctx.scan()?;
            let changes = draft(&ctx.base()?, &now.manifest)
                .into_iter()
                .filter(|c| !is_scratch_notes(c.path.as_str()))
                .collect::<Vec<_>>();
            Ok(summary_of(&ctx.card, &changes))
        })
    }

    /// The data of `child_finished`, read before the card is freed.
    pub(crate) fn child_finished_event(&self, card: &FolderCard, unlanded: usize) -> Value {
        let tip = self.store.tip().0;
        let born = card.lineage.born_tip.unwrap_or(tip);
        let entered: Vec<u64> = self
            .store
            .records(born + 1..=tip)
            .unwrap_or_default()
            .iter()
            .filter(|r| r.folder.as_ref().is_some_and(|f| f.0 == card.id))
            .map(|r| r.id.0)
            .collect();
        let now = now_ms();
        let started = card.task_started_ms.unwrap_or(card.created_unix_ms);
        json!({
            "id": card.id, "parent": card.lineage.parent, "since_ms": started, "expired": false,
            "folder": card.id, "parent_folder": card.lineage.parent, "agent": card.agent,
            "agent_parent": card.lineage.agent_parent, "session": card.lineage.session,
            "subtask": card.lineage.subtask, "task": card.task, "started_ms": started,
            "finished_ms": now, "duration_ms": now.saturating_sub(started),
            "entered": entered, "unlanded": unlanded,
        })
    }

    fn child_summary(&self, card: &FolderCard) -> Value {
        summary_of(card, &self.card_draft(card).unwrap_or_default())
    }

    /// `child list`: the agent of a folder and its active children, read without locking the folder or taking a
    /// photo (a hook asks this on every tool call).
    pub fn child_list(&self, folder: &str) -> Result<Value> {
        let card = FolderCard::load(&self.cards_dir(), folder)?;
        Ok(json!({
            "folder": card.id,
            "path": card.path,
            "agent": card.agent,
            "task": card.task,
            "children": self.children_of(folder),
        }))
    }

    /// The active child folders of `parent`, for its `status`.
    pub(crate) fn children_of(&self, parent: &str) -> Vec<Value> {
        self.list_cards()
            .unwrap_or_default()
            .iter()
            .filter(|c| c.state == FolderState::Busy && c.lineage.parent.as_deref() == Some(parent))
            .map(|c| self.child_summary(c))
            .collect()
    }

    /// `child finish` (the sub-agent stopped): a folder without draft is released; one with draft stays and is
    /// reported, so the caller can ask the agent to land or discard it first.
    pub fn child_finish(&self, folder: &str, caller: Option<&str>) -> Result<Value> {
        let summary = self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            ctx.require_busy()?;
            ctx.photo("child-finish")?;
            Ok(self.child_summary(&ctx.card))
        })?;
        if summary["draft_total"].as_u64() == Some(0) {
            self.release(folder, caller)?;
            return Ok(json!({"folder": folder, "released": true}));
        }
        Ok(
            json!({"folder": folder, "released": false, "draft_total": summary["draft_total"], "paths": summary["paths"]}),
        )
    }

    /// `adopt`: the parent takes the draft of a child folder as its own (merged in, nothing lands), and the child
    /// folder is released. Refuses, changing nothing, when the two drafts clash.
    pub fn adopt(&self, parent: &str, child: &str, caller: Option<&str>) -> Result<Value> {
        let (child_base, child_photo, child_agent) = self.with_folder(child, |ctx| {
            if ctx.card.lineage.parent.as_deref() != Some(parent) {
                return Err(JigError::invalid(tr!(
                        es: "{child} no es una carpeta hija de {parent}",
                        en: "{child} is not a child folder of {parent}"
                )));
            }
            ctx.require_busy()?;
            let photo = ctx.photo("adopt")?;
            Ok((ctx.base()?, photo.manifest, ctx.card.agent.clone()))
        })?;
        let (_, _, cfg) = self.tip_state()?;
        let kit = MergeKit::new(&self.store, &cfg)?;
        let taken = child_base_delta(&child_base, &child_photo);
        let adopted = self.with_folder(parent, |ctx| {
            ctx.check_owner(caller)?;
            ctx.require_busy()?;
            let photo = ctx.photo("adopt")?;
            let base = ctx.base()?;
            let merged = merge_files(&child_base, &photo.manifest, &child_photo, &kit.merger());
            if !merged.conflicts.is_empty() {
                let paths: Vec<&str> = merged.conflicts.iter().map(|c| c.path.as_str()).collect();
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(
                            es: "el borrador de {child} choca con el tuyo en {}; entra el tuyo antes o separa lo que toca lo mismo",
                            en: "{child}'s draft clashes with yours in {}; land yours first or split off what touches the same",
                        paths.join(", ")
                    ),
                )
                .with_details(json!({"reason": "adopt_conflict", "paths": paths})));
            }
            let base_tx = ctx.card.base_tx;
            ctx.rebase_apply(&photo.manifest, &merged.merged, &base, TxId(base_tx))?;
            Ok(())
        });
        adopted?;
        // The child's draft is the parent's now.
        self.release_discarding(child, child_agent.as_deref())?;
        Ok(json!({
            "adopted": child,
            "into": parent,
            "files": change_summary(&taken, 50),
            "next": msg!(
                es: "el borrador de la hija ya es tuyo; entra con jig land \"por qué\"",
                en: "the child's draft is now yours; land it with jig land \"why\""
            ).get()
        }))
    }

    /// Folders of the same identity and another task, for `start`'s warning.
    pub(crate) fn other_busy_of(&self, agent: &str, task: &str) -> Vec<Value> {
        self.list_cards()
            .unwrap_or_default()
            .iter()
            .filter(|c| {
                c.state == FolderState::Busy
                    && c.agent_explicit
                    && c.agent.as_deref() == Some(agent)
                    && c.task.as_deref() != Some(task)
            })
            .map(|c| json!({"folder": c.id, "task": c.task, "path": c.path}))
            .collect()
    }
}

/// One child folder with its draft, as `child find` and `child list` show it.
fn summary_of(card: &FolderCard, draft: &[jig_types::Change]) -> Value {
    json!({
        "folder": card.id,
        "path": card.path,
        "agent": card.agent,
        "task": card.task,
        "subtask": card.lineage.subtask,
        "parent_folder": card.lineage.parent,
        "baseline": card.lineage.baseline,
        "draft_total": draft.len(),
        "paths": draft.iter().take(20).map(|c| c.path.as_str()).collect::<Vec<_>>(),
    })
}

fn child_base_delta(base: &Manifest, photo: &Manifest) -> Vec<jig_types::Change> {
    draft(base, photo)
}

/// The paths of `draft` a selection picks: an exact path, a directory prefix or a `*`/`**` pattern.
pub fn select_paths(draft: &[jig_types::Change], patterns: &[String]) -> Result<BTreeSet<String>> {
    let mut globs = Vec::new();
    for p in patterns {
        let p = p.trim().trim_end_matches('/');
        globs.push((
            p.to_string(),
            jig_core::Glob::new(p).map_err(JigError::invalid)?,
        ));
    }
    Ok(draft
        .iter()
        .map(|c| c.path.as_str())
        .filter(|path| {
            globs.iter().any(|(p, g)| {
                *path == p || path.starts_with(&format!("{p}/")) || g.matches_exact(path)
            })
        })
        .map(str::to_string)
        .collect())
}

/// One group of a `split`: the paths that enter together, under their own task and motive.
pub struct SplitGroup {
    /// Exact paths, directories or patterns of the draft.
    pub paths: Vec<String>,
    /// The task the group enters under (the folder's when absent).
    pub task: Option<String>,
    /// The motive of the group.
    pub motive: String,
}

impl Project {
    /// `split`: a draft that mixes tasks enters as several changes, each with its own task and motive; what no
    /// group takes stays as draft. Everything is checked before anything enters; a group that fails stops the
    /// rest, and the answer says which ones already entered.
    // One argument per field of the request.
    #[allow(clippy::too_many_arguments)]
    pub fn split(
        &self,
        request_id: &str,
        folder: &str,
        caller: Option<&str>,
        groups: &[SplitGroup],
        replace: &[String],
        clobber_guard: bool,
        dry_run: bool,
    ) -> Result<Value> {
        if groups.is_empty() {
            return Err(JigError::invalid(
                msg!(
                    es: "jig split necesita al menos un grupo (--paths …)",
                    en: "jig split needs at least one group (--paths …)"
                )
                .get(),
            )
            .with_next(
                msg!(
                    es: "jig split --paths <rutas> --task \"otra tarea\"",
                    en: "jig split --paths <paths> --task \"another task\""
                )
                .get(),
            ));
        }
        // Every group enters through `land`: without a connection they would queue up half split.
        if !dry_run && self.replica().is_some() {
            self.pull_if_moved()?;
        }
        let planned: Vec<BTreeSet<String>> = self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            ctx.require_busy()?;
            // Each group enters through `land`, which would send a waiting one first without a word
            // of it: the split is not started.
            if !dry_run && let Some(reason) = ctx.waiting_reason()? {
                let reason = reason.lines().next().unwrap_or_default();
                return Err(JigError::invalid(tr!(es: "hay un envío pendiente «{reason}» y jig split no lo envía: entra primero el primer grupo con jig land --paths, que lo envía antes, y repite el split con el resto", en: "a land is still waiting “{reason}” and jig split does not send it: land the first group with jig land --paths, which sends it first, then run the split again with the rest"))
                .with_details(json!({"reason": "pending_land"}))
                .with_next("jig land --paths"));
            }
            let photo = ctx.photo("split")?;
            let mine = draft(&ctx.base()?, &photo.manifest);
            let cfg = ctx.p.tip_config()?;
            let mut taken: BTreeSet<String> = BTreeSet::new();
            let mut out = Vec::new();
            for (i, g) in groups.iter().enumerate() {
                if g.paths.is_empty() {
                    return Err(JigError::invalid(tr!(es: "el grupo {} no tiene rutas", en: "group {} has no paths",
                        i + 1
                    )));
                }
                for pattern in &g.paths {
                    if select_paths(&mine, std::slice::from_ref(pattern))?.is_empty() {
                        return Err(JigError::invalid(tr!(
                                es: "«{pattern}» no coincide con nada del borrador; mira jig status",
                                en: "“{pattern}” matches nothing in the draft; see jig status"
                        ))
                        .with_details(json!({"reason": "split_unknown_path", "path": pattern}))
                        .with_next("jig status"));
                    }
                }
                let chosen = select_paths(&mine, &g.paths)?;
                if let Some(dup) = chosen.iter().find(|p| taken.contains(*p)) {
                    return Err(JigError::invalid(tr!(
                            es: "{dup} está en dos grupos; un archivo entra en uno solo",
                            en: "{dup} is in two groups; a file goes in only one"
                    ))
                    .with_details(json!({"reason": "split_overlap", "path": dup})));
                }
                let part: Vec<_> = mine
                    .iter()
                    .filter(|c| chosen.contains(c.path.as_str()))
                    .cloned()
                    .collect();
                if clobber_guard {
                    crate::clobber::guard(ctx.p, &cfg, ctx.card.base_tx, &part, replace)?;
                }
                taken.extend(chosen.iter().cloned());
                out.push(chosen);
            }
            Ok(out)
        })?;
        let plan: Vec<Value> = groups
            .iter()
            .zip(&planned)
            .map(|(g, files)| json!({"task": g.task, "motive": g.motive, "files": files}))
            .collect();
        if dry_run {
            return Ok(json!({"dry_run": true, "groups": plan}));
        }
        let mut entered = Vec::new();
        for (i, g) in groups.iter().enumerate() {
            let extras = crate::dossier::LandExtras {
                paths: g.paths.clone(),
                record_task: g.task.clone(),
                replace: replace.to_vec(),
                clobber_guard,
                ..Default::default()
            };
            self.dossier.set_extras(folder, extras);
            let landed = self.land(
                &format!("{request_id}-split{i}"),
                folder,
                caller,
                &g.motive,
                false,
                false,
            );
            self.dossier.clear_extras(folder);
            match landed {
                // The connection went away in between: what is left stays as a draft.
                Ok(v) if v["queued"] == true => {
                    let local = v["local"].as_str().unwrap_or_default();
                    let n = i + 1;
                    return Err(JigError::new(
                        ErrorCode::Unavailable,
                        tr!(es: "sin conexión: el grupo {n} quedó en cola {local} y se envía solo; los demás siguen como borrador", en: "no connection: group {n} is queued as {local} and is sent by itself; the others stay as a draft"),
                    )
                    .with_details(json!({"reason": "split_partial", "entered": entered})));
                }
                Ok(v) => entered.push(
                    json!({"group": i + 1, "tx": v["tx"], "task": g.task, "files": planned[i]}),
                ),
                Err(mut e) => {
                    let done = entered.clone();
                    e.message = tr!(
                            es: "{} (el grupo {} no entró; ya entraron {} grupos antes)",
                            en: "{} (group {} did not land; {} groups landed before it)",
                        e.message,
                        i + 1,
                        done.len()
                    );
                    return Err(e.with_details(json!({"reason": "split_partial", "entered": done})));
                }
            }
        }
        Ok(json!({"split": true, "entered": entered, "next": msg!(
                es: "lo que ningún grupo tomó sigue como borrador en la carpeta",
                en: "what no group took stays as a draft in the folder"
            ).get()}))
    }
}

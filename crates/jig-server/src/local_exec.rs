//! The hooks of `jigd`, which works on folders of this machine and runs commands in them.

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jig_runner::exec::{self, Workspace};
use jig_types::{ErrorCode, JigError, Manifest, RelPath, TxId, TxRecord};
use serde_json::{Value, json};

use crate::affected::{Ask, Picked};
use crate::batch::{
    BATCH_DIR, BATCH_ID, GateRun, LIST_CAP, Regenerated, check_failure, zone_failure,
};
use crate::batchdir;
use crate::card::{FolderCard, FolderState};
use crate::config::ProjectConfig;
use crate::hooks::{
    AutoPhotographer, BatchGate, Executor, Folders, Hooks, LandRoute, NoExecutor, NoGate, Upstream,
    VerifyHooks,
};
use crate::inline_land::{
    FolderLand, InlineFile, Sides, check_sent, edited, merge_refusal, started_from,
};
use crate::project::{FolderCtx, Project};
use crate::run::{CommandOutcome, RunSpec, run_shell};
use crate::server::Server;
use crate::util::{Result, now_ms};
use crate::verify::{ExecPlan, Executed, Select, VERIFY_ID, VERIFY_SLOT};

/// Commands run in this process.
#[derive(Debug)]
struct LocalExecutor;

impl Executor for LocalExecutor {
    fn refusal(&self) -> Option<&'static str> {
        // Project commands are `sh -c` lines and need the limits of a process group.
        cfg!(windows).then_some("windows")
    }

    fn shell(&self, spec: &RunSpec<'_>) -> Result<CommandOutcome> {
        run_shell(spec)
    }

    /// The embedded runner, in the verifier folder.
    fn verify(&self, p: &Project, cfg: &ProjectConfig, plan: ExecPlan<'_>) -> Result<Executed> {
        p.ensure_verify_dir()?;
        p.with_folder(VERIFY_ID, |ctx| {
            // Writing the folder and regenerating make references: inside the gate. The battery itself
            // runs outside it, so a collection never waits for (nor freezes the project during) a run.
            let (regenerated, gate) = {
                let gate = p.ext.gate.enter();
                let from = ctx.scan()?.manifest;
                if from != *plan.tree {
                    ctx.wait_new_second();
                }
                ctx.apply(&from, plan.tree)?;
                ctx.mark_used();
                ctx.drop_stale_outputs(cfg, plan.regen, plan.tree)?;
                let regenerated = if plan.regen.is_empty() {
                    Vec::new()
                } else {
                    ctx.regenerate(cfg, plan.regen)?
                };
                (regenerated, gate)
            };
            drop(gate);
            let (task, given) = plan.what.task(cfg);
            let ran = exec::execute(&mut InFolder { ctx, cfg }, &task);
            ctx.mark_used();
            let ran = ran?;
            Ok(Executed {
                regenerated,
                run: ran.run,
                ran_as: ran.command.clone(),
                command: ran.command,
                scope: match ran.scope {
                    exec::Scope::Full => "full",
                    exec::Scope::Affected => "affected",
                    exec::Scope::Unchanged => "unchanged",
                    exec::Scope::Check => "check",
                    exec::Scope::Given => given,
                },
                fallback: ran.fallback,
                selected: ran.selected,
                env: ran.env,
                by: None,
            })
        })
    }
}

/// The gate of a batch, run in the batch folder.
#[derive(Debug)]
struct FolderGate;

impl BatchGate for FolderGate {
    fn run(
        &self,
        p: &Project,
        gate: GateRun<'_>,
    ) -> Result<std::result::Result<Regenerated, JigError>> {
        let GateRun {
            cfg,
            target,
            requests,
            check,
            touched,
            ran_check,
            seen,
        } = gate;
        let keep_paths = cfg.batch_keep()?;
        p.ensure_batch_dir()?;
        p.with_folder(BATCH_ID, |ctx| {
            // The gate must run on exactly the tree that enters (review RA2, RA8).
            let keep = batchdir::Keep::open(&ctx.path(), target, &keep_paths)?;
            let mut from = ctx.scan()?.manifest;
            from.entries
                .retain(|p, _| target.get(p).is_some() || !keep.covers(p.as_str()));
            let runs = check.is_some() || !touched.is_empty() || !requests.is_empty();
            if runs && from != *target {
                ctx.wait_new_second();
            }
            ctx.apply(&from, target)?;
            ctx.make_exact(target, &keep)?;
            ctx.drop_stale_outputs(cfg, requests, target)?;
            let regenerated = if requests.is_empty() {
                Vec::new()
            } else {
                match ctx.regenerate(cfg, requests) {
                    Ok(done) => done,
                    // Its author gets the error; the rest of the batch goes on.
                    Err(e) if matches!(e.code, ErrorCode::CheckFailed | ErrorCode::Unsupported) => {
                        return Ok(Err(e.server_path(ctx.path())));
                    }
                    Err(e) => return Err(e),
                }
            };
            // When nothing of the project runs here, the change enters untested.
            if check.is_some() || !touched.is_empty() {
                seen.exec_off = ctx.p.exec_off();
            }
            if let Some(command) = check
                && ctx.p.runs_commands()
            {
                *ran_check = true;
                let limit = cfg.check_timeout();
                let out = ctx.run(command, cfg, Some(limit))?;
                if !out.success() {
                    return Ok(Err(
                        check_failure(command, &out, limit).server_path(ctx.path())
                    ));
                }
                seen.check = Some(jig_types::RanCommand {
                    command: command.to_string(),
                    duration_ms: out.duration_ms,
                });
            }
            for zone in touched {
                if let Some(command) = &zone.command
                    && ctx.p.runs_commands()
                {
                    let out = ctx.run(command, cfg, Some(zone.timeout))?;
                    if !out.success() {
                        return Ok(Err(
                            zone_failure(zone, command, &out).server_path(ctx.path())
                        ));
                    }
                    seen.zones.push(jig_types::RanCommand {
                        command: zone.name.clone(),
                        duration_ms: out.duration_ms,
                    });
                }
            }
            ctx.mark_used();
            Ok(Ok(regenerated))
        })
    }
}

/// The embedded runner's workspace: the verifier folder.
struct InFolder<'a, 'p> {
    ctx: &'a mut crate::project::FolderCtx<'p>,
    cfg: &'a ProjectConfig,
}

impl Workspace for InFolder<'_, '_> {
    fn dir(&self) -> PathBuf {
        self.ctx.path()
    }

    fn battery(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome> {
        let line = self.ctx.p.niced(line);
        self.ctx.run(&line, self.cfg, Some(timeout))
    }

    fn helper(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome> {
        self.ctx.run(line, self.cfg, Some(timeout))
    }
}

/// What the `affected` command said, or why it could not be used (the shared path, `crate::affected`).
pub(crate) fn pick_affected(
    ctx: &mut crate::project::FolderCtx<'_>,
    cfg: &ProjectConfig,
    s: &Select<'_>,
    affected: &str,
    zone_env: &str,
) -> std::result::Result<Picked, String> {
    let dir = ctx.path().to_path_buf();
    crate::affected::pick(
        &Ask {
            affected,
            changed: s.changed,
            base_tx: s.base_tx,
            tip_tx: s.tip_tx,
            zone_env,
            dir: &dir,
        },
        s.v.affected_timeout,
        |line, limit| ctx.run(line, cfg, Some(limit)).map_err(|e| e.message),
    )
}

impl FolderCtx<'_> {
    /// Leaves the batch folder holding exactly `target`: removes what the tree does not hold
    /// (outside the environment kept between runs) and checks, with a new scan, that the folder
    /// now reads as `target`. A path `apply` skipped (the folder's ignore rules hide it, something
    /// is in its way) or any other difference means the gate would run on another tree than the one
    /// that enters, so nothing enters (review RA2).
    fn make_exact(&mut self, target: &Manifest, keep: &batchdir::Keep) -> Result<()> {
        let root = self.path();
        batchdir::purge(&root, target, keep)?;
        let mut now = self.scan()?.manifest;
        now.entries
            .retain(|p, _| target.get(p).is_some() || !keep.covers(p.as_str()));
        if now == *target {
            return Ok(());
        }
        let mut paths: BTreeSet<&RelPath> = BTreeSet::new();
        for (p, e) in &now.entries {
            if target.get(p) != Some(e) {
                paths.insert(p);
            }
        }
        for (p, e) in &target.entries {
            if now.get(p) != Some(e) {
                paths.insert(p);
            }
        }
        let total = paths.len();
        let shown: Vec<&str> = paths
            .into_iter()
            .take(LIST_CAP)
            .map(RelPath::as_str)
            .collect();
        Err(JigError::internal(tr!(
                es: "la carpeta del lote no quedó igual al árbol que entra ({total} ruta(s) distintas, por ejemplo {}); no entra nada. Si las reglas de ignorado de la carpeta ocultan archivos que el tronco sí tiene, corrige esas reglas",
                en: "the batch folder did not end up equal to the tree being landed ({total} different path(s), for example {}); nothing lands. If the folder's ignore rules hide files that trunk does have, fix those rules",
            shown.iter().take(3).copied().collect::<Vec<_>>().join(", ")
        ))
        .with_details(json!({
            "reason": "batch_tree_mismatch",
            "paths": shown,
            "paths_more": total.saturating_sub(shown.len()),
        })))
    }
}

impl Project {
    /// Makes sure the verifier folder exists and is a working copy of the project (cloned from the
    /// template like any folder and kept between runs so its build caches stay warm).
    fn ensure_verify_dir(&self) -> Result<()> {
        let ready = match FolderCard::load(&self.cards_dir(), VERIFY_ID) {
            Ok(card) => card.state == FolderState::Busy && Path::new(&card.path).is_dir(),
            Err(e) if e.code == ErrorCode::NotFound => false,
            Err(e) => return Err(e),
        };
        if ready {
            return Ok(());
        }
        let path = self.verify_dir();
        let _ = std::fs::remove_dir_all(&path);
        let card = FolderCard {
            id: VERIFY_ID.into(),
            project: self.base_name().to_string(),
            path: path.to_string_lossy().into_owned(),
            state: FolderState::Creating,
            task: Some(msg!(es: "verificación", en: "verification").es.into()),
            agent: Some(msg!(es: "verificación", en: "verification").es.into()),
            model: None,
            human: None,
            responsible: None,
            graft: None,
            agent_explicit: true,
            base: self.store.put_manifest(&Manifest::new())?,
            base_tx: 0,
            slot: VERIFY_SLOT,
            photos: Vec::new(),
            next_photo: 1,
            landed_tx: 0,
            queued: Vec::new(),
            created_unix_ms: now_ms(),
            pending: None,
            task_started_ms: None,
            for_request_ms: None,
            clone_mode: None,
            marked: Vec::new(),
            lineage: Default::default(),
            main: false,
            follow: false,
            main_token: None,
        };
        self.store.sync_blobs()?;
        card.save(&self.cards_dir())?;
        let made = {
            let _gate = self.ext.gate.enter();
            self.with_folder(VERIFY_ID, |ctx| ctx.populate())
        };
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(self.cards_dir().join(format!("{VERIFY_ID}.json")));
        }
        made
    }

    /// Makes sure the batch folder exists and is a working copy of the project (cloned from the
    /// template like any folder, kept between batches so its build caches stay warm).
    pub(crate) fn ensure_batch_dir(&self) -> Result<()> {
        let ready = match FolderCard::load(&self.cards_dir(), BATCH_ID) {
            Ok(card) => card.state == FolderState::Busy && Path::new(&card.path).is_dir(),
            Err(e) if e.code == ErrorCode::NotFound => false,
            Err(e) => return Err(e),
        };
        if ready {
            return Ok(());
        }
        let path = self.scratch_root().join(BATCH_DIR);
        // Whatever an interrupted creation left is ours to remove.
        let _ = std::fs::remove_dir_all(&path);
        let card = FolderCard {
            id: BATCH_ID.into(),
            project: self.base_name().to_string(),
            path: path.to_string_lossy().into_owned(),
            state: FolderState::Creating,
            task: Some("lotes".into()),
            agent: Some("lotes".into()),
            model: None,
            human: None,
            responsible: None,
            graft: None,
            agent_explicit: true,
            base: self.store.put_manifest(&Manifest::new())?,
            base_tx: 0,
            slot: 0,
            photos: Vec::new(),
            next_photo: 1,
            landed_tx: 0,
            queued: Vec::new(),
            created_unix_ms: now_ms(),
            pending: None,
            task_started_ms: None,
            for_request_ms: None,
            clone_mode: None,
            marked: Vec::new(),
            lineage: Default::default(),
            main: false,
            follow: false,
            main_token: None,
        };
        self.store.sync_blobs()?;
        card.save(&self.cards_dir())?;
        let made = self.with_folder(BATCH_ID, |ctx| ctx.populate());
        if made.is_err() {
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(self.cards_dir().join(format!("{BATCH_ID}.json")));
        }
        made
    }
}

/// A `land` with its files inside, made in a folder of its own that is handed back afterwards.
#[derive(Debug)]
struct LocalLand;

impl LandRoute for LocalLand {
    fn land_through_folder(&self, server: &Server, land: FolderLand<'_, '_>) -> Result<Value> {
        let FolderLand {
            request_id,
            args,
            project,
            files,
            base,
            extras,
            mut named,
        } = land;
        let label = extras.record_task.clone().unwrap_or_default();
        // A task of its own, so that `start` never hands over a folder somebody is working in.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let task = format!(
            "{label} [{}-{}]",
            now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let agent = args.opt_str("agent")?;
        let started = project.start_core(
            &task,
            agent,
            args.opt_str("model")?,
            args.opt_str("human")?,
            crate::caller::responsible_of(args)?.as_ref(),
            true,
        )?;
        let folder = started["folder"]
            .as_str()
            .ok_or_else(|| {
                JigError::internal(
                    msg!(es: "start sin carpeta", en: "start without a folder").get(),
                )
            })?
            .to_string();
        // `release` announces the folder; its start is announced too, for whoever follows the diary.
        project.emit(
            "folder_started",
            json!({"folder": folder, "agent": agent, "task": task, "base_tx": started["base_tx"]}),
        );
        let trial = jig_store::Trial::new(false);
        let mut undo = None;
        let landed = trial.run(|| {
            write_files(project, &folder, files, base, &mut undo).and_then(|sides| {
                // The folder names them now, and a refusal for room must be able to take them back.
                drop(named.take());
                server
                    .land_folder(request_id, args, &folder, extras)
                    .map_err(|e| match base {
                        Some(n) => merge_refusal(project, e, &sides, n),
                        None => e,
                    })
            })
        });
        let full = matches!(&landed, Err(e) if e.code == ErrorCode::QuotaExceeded);
        // Refused for room: the folder goes back to the trunk, so that nobody stores those files later.
        if full && let Some((before, written, tx)) = undo {
            let back = project.with_folder(&folder, |ctx| {
                ctx.scratch = true;
                ctx.rebase_apply(&written, &before, &before, TxId(tx))?;
                Ok(())
            });
            if let Err(e) = back {
                server.log_event(
                    json!({"event": "inline_undo_failed", "folder": folder, "message": e.message}),
                );
            }
        }
        // Whatever happened, the folder is nobody's: a refused change is not kept as a draft.
        // The card is read as it is: a write left unfinished must not keep the folder busy.
        let held = FolderCard::load(&project.cards_dir(), &folder)
            .is_ok_and(|card| card.state == FolderState::Busy);
        if held {
            match project.release_scratch(&folder, agent) {
                Ok(released) if !released["warnings"].is_null() => server.log_event(
                    json!({"event": "inline_release_warning", "folder": folder, "warnings": released["warnings"]}),
                ),
                Ok(_) => {}
                Err(e) => server.log_event(
                    json!({"event": "inline_release_failed", "folder": folder, "message": e.message}),
                ),
            }
        }
        if full {
            project.forget_refused(&folder, trial.stored(), true);
        }
        landed
    }
}

/// The folders of the agents, after a restart and before a collection.
#[derive(Debug)]
struct LocalFolders;

impl Folders for LocalFolders {
    fn photograph(
        &self,
        server: &Arc<Server>,
        net_config: Option<&Path>,
    ) -> Option<Box<dyn AutoPhotographer>> {
        let tuning = crate::net::load_auto_photos(&server.home, net_config);
        Some(Box::new(crate::autophoto::AutoPhotos::start(
            server, tuning,
        )))
    }

    fn recover(&self, p: &Project) -> Result<(usize, usize, usize)> {
        // Leftover commands first: their pid files live in the folders the recovery may remove.
        let killed = p.reap_leftover_commands()?;
        let (abandoned, released) = p.recover_reservations()?;
        Ok((killed, abandoned, released))
    }

    /// On a project with a quota, a free folder keeps no photo of what a refused `land` left in it
    /// (reason `land` or `rebase`; its files are still there), nor a stat cache that names contents.
    fn forget_refused_photos(&self, p: &Project) -> Result<()> {
        if p.quota_bytes()?.is_none() {
            return Ok(());
        }
        for card in p.list_cards()? {
            if card.state != FolderState::Free || card.id == BATCH_ID || card.id == VERIFY_ID {
                continue;
            }
            p.with_folder(&card.id, |ctx| {
                if ctx.card.state != FolderState::Free {
                    return Ok(());
                }
                ctx.card
                    .photos
                    .retain(|p| p.reason != "land" && p.reason != "rebase");
                ctx.forget_scan();
                ctx.save()
            })?;
        }
        Ok(())
    }
}

/// The repairer (F11).
#[derive(Debug)]
struct LocalRepairs;

impl VerifyHooks for LocalRepairs {
    fn started(&self, p: &Arc<Project>) {
        crate::repair::start_worker(p);
    }

    fn reverted(&self, p: &Project, culprit: &TxRecord, revert_tx: u64, tests: &[String]) {
        p.repair_after_revert(culprit, revert_tx, tests);
    }

    fn repairs(&self, p: &Project) -> Vec<Value> {
        p.repair_panel()
    }

    fn repair_of(&self, p: &Project, of: u64) -> Option<Value> {
        p.repair_brief(of)
    }
}

/// A project that may be a replica of a server's.
#[derive(Debug)]
struct LocalUpstream;

impl Upstream for LocalUpstream {
    fn written_elsewhere(&self, p: &Project) -> bool {
        p.replica().is_some()
    }

    fn require_trust(&self, p: &Project, cfg: &ProjectConfig) -> Result<()> {
        p.require_trust(cfg)
    }
}

impl Hooks {
    /// Everything on this machine. Only a person's program has this (feature `person`).
    #[cfg(feature = "person")]
    pub(crate) fn local() -> Hooks {
        Hooks {
            executor: Arc::new(LocalExecutor),
            gate: Arc::new(FolderGate),
            folders: Arc::new(LocalFolders),
            verify: Arc::new(LocalRepairs),
            upstream: Arc::new(LocalUpstream),
            land: Some(Arc::new(LocalLand)),
            serving: Default::default(),
        }
    }

    /// `[server] host_only` in a person's program: the folders are still there, nothing runs in them.
    #[cfg(feature = "person")]
    pub(crate) fn local_without_exec() -> Hooks {
        Hooks {
            executor: Arc::new(NoExecutor),
            gate: Arc::new(NoGate),
            folders: Arc::new(LocalFolders),
            verify: Arc::new(LocalRepairs),
            upstream: Arc::new(LocalUpstream),
            land: Some(Arc::new(LocalLand)),
            serving: Default::default(),
        }
    }
}

/// What a project has until the server puts its own on it: the program's own kind.
impl Default for Hooks {
    fn default() -> Hooks {
        #[cfg(feature = "person")]
        return Hooks::local();
        #[cfg(not(feature = "person"))]
        Hooks::hosting_only()
    }
}

/// Writes the files into the fresh folder and checks that they are part of its draft.
fn write_files(
    project: &Project,
    folder: &str,
    files: &[InlineFile],
    base: Option<u64>,
    undo: &mut Option<(Manifest, Manifest, u64)>,
) -> Result<Sides> {
    project.with_folder(folder, |ctx| {
        let current = Arc::new(ctx.base()?);
        let old = match base {
            Some(n) => started_from(&ctx.p.store, &current, files, n)?,
            None => Arc::clone(&current),
        };
        let next = edited(&ctx.p.store, &old, files)?;
        // Before anything is written: a blocked file left in the folder would make every scan of it
        // fail, and with it every `start` that reuses it.
        check_sent(project, &next, files)?;
        let tx = base.unwrap_or(ctx.card.base_tx);
        *undo = Some((Manifest::clone(&current), next.clone(), ctx.card.base_tx));
        ctx.scratch = true;
        ctx.rebase_apply(&current, &next, &old, TxId(tx))?;
        let written = ctx.photo("land")?.manifest;
        let lost: Vec<&str> = files
            .iter()
            .filter(|f| {
                let want = f.content.as_ref().map(|c| c.hash);
                written.get(&f.path).map(|e| e.hash) != want
            })
            .map(|f| f.path.as_str())
            .collect();
        if lost.is_empty() {
            return Ok(Sides {
                old,
                mine: Arc::new(next),
            });
        }
        Err(JigError::invalid(tr!(
                es: "{} no puede entrar: el proyecto ignora esa ruta",
                en: "{} cannot land: the project ignores that path",
            lost.join(", ")
        ))
        .with_details(json!({"reason": "ignored_path", "paths": lost})))
    })
}

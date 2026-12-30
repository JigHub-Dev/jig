//! More than one trunk per project (petition P1, alternative A).
//!
//! A project has `principal`, which is the project as it always was, and any number of named trunks,
//! each exactly what a trunk always was: its own log (`@1`, `@2`…), its own green, culprit and
//! reversion, its own swarm of folders, its own queue and diary. The contents are shared, so a trunk
//! costs no data. Every trunk is served by its own [`Project`] value (the *instance* of the trunk);
//! the instance of a trunk other than `principal` is known to the server as `<project>~<slug>`, a name
//! no project can have, and that key is also what its folder ids start with (`jig~v1-01`).
//!
//! A request names a trunk with the `trunk` argument or by writing a reference as `v1@12`; `dispatch`
//! then points `project` at the instance, and everything below it works as it did. Answers carry the
//! `trunk` they come from.
//!
//! Who may create, close and graft trunks is the scope class `trunk` (an agent as much as a person);
//! `[trunks] max` bounds how many are open; a trunk nobody works on is closed by itself (§5.1).

// lang:file

use jig_types::{msg, tr};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock, Weak};

use jig_store::TrunkMeta;
use jig_types::{
    Author, BornFrom, Dossier, ErrorCode, JigError, TxId, TxKind, TxRecord,
    trunk::{self, PRINCIPAL, TxRef},
};
use serde_json::{Value, json};

use crate::caller;
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The copies before a first trunk running now, by home and project: files and bytes to copy, and
/// how far each is.
type Copies = BTreeMap<(PathBuf, String), (u64, u64, Arc<jig_store::BackupProgress>)>;
static COPIES: Mutex<Copies> = Mutex::new(BTreeMap::new());

/// Refuses a trunk whose name is taken, or one more than the project allows.
fn refuse_new_trunk(root: &Project, project_name: &str, name: &str) -> Result<()> {
    let metas = root.store.trunk_metas()?;
    if metas.iter().any(|m| m.name == name) {
        return Err(JigError::new(
            ErrorCode::Conflict,
            tr!(es: "el tronco {name} ya existe", en: "trunk {name} already exists"),
        )
        .with_details(json!({"next": format!("jig trunk show {name}")})));
    }
    let open: Vec<&TrunkMeta> = metas.iter().filter(|m| m.is_open()).collect();
    let max = root.trunk_limit();
    if open.len() + 1 >= max {
        return Err(JigError::new(
            ErrorCode::TrunkLimit,
            tr!(es: "el proyecto {project_name} ya tiene {} troncos abiertos (el máximo es {max}, principal incluido: [trunks] max de jig.toml)", en: "project {project_name} already has {} open trunks (the maximum is {max}, principal included: [trunks] max in jig.toml)",
                open.len() + 1
            ),
        )
        .with_details(json!({
            "open": std::iter::once(PRINCIPAL.to_string()).chain(open.iter().map(|m| m.name.clone())).collect::<Vec<_>>(),
            "closable": open.iter().filter(|m| !m.keep).map(|m| m.name.clone()).collect::<Vec<_>>(),
            "max": max,
            "reason": "trunks_max",
            "next": msg!(es: "jig trunk close <nombre> cierra un tronco que ya no uses; [trunks] max en jig.toml sube el límite", en: "jig trunk close <name> closes a trunk you no longer use; [trunks] max in jig.toml raises the limit").get(),
        })));
    }
    Ok(())
}

/// The name of the first trunk.
pub const PRINCIPAL_NAME: &str = PRINCIPAL;

/// Default of `[trunks] max`: open trunks of a project, `principal` included.
pub const DEFAULT_MAX_TRUNKS: usize = 8;
/// Default of `[trunks] idle_close`.
pub const DEFAULT_IDLE_CLOSE: &str = "14d";
/// Default of `[trunks] idle_close_for`: the trunks nobody is expected to tend by hand.
pub const DEFAULT_IDLE_FOR: [&str; 2] = ["external", "propuesta/*"];
/// How often the idle trunks are looked at while the server runs (`JIG_TRUNK_IDLE_CHECK_MS` changes it,
/// for tests).
pub fn idle_check_every() -> std::time::Duration {
    std::env::var("JIG_TRUNK_IDLE_CHECK_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(
            std::time::Duration::from_secs(60),
            std::time::Duration::from_millis,
        )
}

/// Held while a trunk is created, and by `project_delete` while it removes a project.
pub(crate) static CREATING_TRUNK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The trunks of one project: how an instance finds its siblings.
#[derive(Debug)]
pub struct Family {
    /// The name of the project.
    pub name: String,
    /// Held while a folder is chosen: the slots (and so the ports) of a project's folders are numbered
    /// across its trunks, so two trunks never hand out the same one.
    pub(crate) alloc: std::sync::Mutex<()>,
    /// Held by the one collection (`gc`) of the project at a time: its trunks share the contents.
    pub(crate) collecting: std::sync::Mutex<crate::gc::Memory>,
    /// Held for each few files a collection removes. Who deletes the project waits for it once: from
    /// then on the paths may be those of a new project of the same name.
    pub(crate) removing: std::sync::Mutex<()>,
    /// What queued changes of any trunk rely on, which `gc` must not delete.
    pub(crate) pins: crate::gc::Pins,
    members: RwLock<BTreeMap<String, Weak<Project>>>,
}

impl Family {
    pub(crate) fn new(name: &str) -> Family {
        Family {
            name: name.to_string(),
            alloc: std::sync::Mutex::new(()),
            collecting: Default::default(),
            removing: std::sync::Mutex::new(()),
            pins: crate::gc::Pins::default(),
            members: RwLock::new(BTreeMap::new()),
        }
    }

    pub(crate) fn register(&self, trunk: &str, project: &Arc<Project>) {
        self.members
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(trunk.to_string(), Arc::downgrade(project));
    }

    /// The instance of `trunk`, when the server has it open.
    pub(crate) fn get(&self, trunk: &str) -> Option<Arc<Project>> {
        self.members
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(trunk)
            .and_then(Weak::upgrade)
    }

    /// The names of the trunks, `principal` first and the rest by name.
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .members
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|n| *n != PRINCIPAL)
            .cloned()
            .collect();
        names.insert(0, PRINCIPAL.to_string());
        names
    }
}

/// The key the server knows an instance by: the project name for `principal`, `<project>~<slug>` for
/// the others. No project name has a `~`.
pub(crate) fn instance_key(project: &str, trunk: &str) -> String {
    if trunk == PRINCIPAL {
        project.to_string()
    } else {
        format!("{project}~{}", trunk::slug(trunk))
    }
}

/// The project an instance key belongs to.
pub(crate) fn base_of(key: &str) -> &str {
    key.split_once('~').map_or(key, |(base, _)| base)
}

/// `14d`, `36h`, `90m`, `45s`; `off` is `None`.
pub(crate) fn parse_duration(text: &str) -> Result<Option<std::time::Duration>> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("off") || t.is_empty() {
        return Ok(None);
    }
    let (digits, unit) = t.split_at(t.len() - 1);
    let n: u64 = digits.parse().map_err(|_| {
        JigError::invalid(tr!(es: "[trunks] idle_close = {text:?}: usa un número y d, h, m o s (por ejemplo 14d), u off", en: "[trunks] idle_close = {text:?}: use a number and d, h, m or s (for example 14d), or off"
        ))
    })?;
    let secs = match unit {
        "d" => n * 86_400,
        "h" => n * 3_600,
        "m" => n * 60,
        "s" => n,
        _ => {
            return Err(JigError::invalid(
                tr!(es: "[trunks] idle_close = {text:?}: usa d, h, m o s, u off", en: "[trunks] idle_close = {text:?}: use d, h, m or s, or off"
                ),
            ));
        }
    };
    Ok(Some(std::time::Duration::from_secs(secs)))
}

/// Whether `name` matches a pattern of `idle_close_for`: exact, or a prefix ending in `*`.
fn matches_pattern(name: &str, pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

/// The `idle_close` of the trunk `name`: the longest pattern of `idle_close_by` that matches it (an
/// exact name beats a prefix), else `idle_close`, else the default.
fn idle_close_of<'a>(cfg: &'a crate::settings::TrunkSettings, name: &str) -> &'a str {
    cfg.idle_close_by
        .iter()
        .filter(|(pattern, _)| matches_pattern(name, pattern))
        .max_by_key(|(pattern, _)| (!pattern.ends_with('*'), pattern.len()))
        .map(|(_, time)| time.as_str())
        .or(cfg.idle_close.as_deref())
        .unwrap_or(DEFAULT_IDLE_CLOSE)
}

impl Project {
    /// The name of this project's trunk (`principal` for the first).
    pub fn trunk(&self) -> &str {
        self.store.trunk()
    }

    /// The name of the project this trunk belongs to.
    pub fn base_name(&self) -> &str {
        &self.family.name
    }

    /// `Closed` when the trunk takes no more changes, folders or syncs.
    pub(crate) fn ensure_open(&self) -> Result<()> {
        if !self.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let meta = self.store.trunk_meta(self.trunk()).ok();
        let reason = meta
            .as_ref()
            .and_then(|m| m.closed_reason.clone())
            .unwrap_or_else(|| "done".into());
        Err(JigError::new(
            ErrorCode::Closed,
            tr!(es: "el tronco {} está cerrado ({reason}): solo se pueden leer; un tronco cerrado no se reabre", en: "trunk {} is closed ({reason}): it can only be read; a closed trunk is not reopened",
                self.trunk()
            ),
        )
        .with_details(json!({
            "trunk": self.trunk(),
            "reason": reason,
            "grafted_to": meta.and_then(|m| m.grafted_to),
            "next": tr!(es: "jig trunk create <nombre> --from {}@{} --purpose \"…\" abre otro desde su punta", en: "jig trunk create <name> --from {}@{} --purpose \"…\" opens another from its tip", self.trunk(), self.store.tip().0),
        })))
    }

    /// Opens the instance of an extra trunk of this (first-trunk) project.
    pub(crate) fn open_trunk_instance(&self, trunk: &str) -> Result<Project> {
        let store = self.store.open_trunk(trunk)?;
        let closed = !self.store.trunk_meta(trunk)?.is_open();
        Ok(Project::build(
            instance_key(self.base_name(), trunk),
            &self.home,
            &self.work_default,
            store,
            Arc::clone(&self.family),
            closed,
        ))
    }

    /// One row of `trunks`: what the trunk is, where it stands and where it came from.
    pub(crate) fn trunk_row(&self) -> Value {
        let meta = self.store.trunk_meta(self.trunk()).ok();
        let panel = self.panel().ok();
        let verdict = |key: &str| panel.as_ref().map(|p| p[key]["tx"].clone());
        let state = if self.closed.load(std::sync::atomic::Ordering::Acquire) {
            "cerrado"
        } else {
            "abierto"
        };
        let busy = self
            .list_cards()
            .map(|cards| {
                cards
                    .iter()
                    .filter(|c| c.state != crate::card::FolderState::Free && !c.main)
                    .count()
            })
            .unwrap_or(0);
        let last_land_ms = self
            .store
            .record_head(self.store.tip())
            .ok()
            .map(|r| r.time_unix_ms);
        // When the server will close it for being idle: never while a folder works on it.
        let idle_close_ms = self.idle_limit_ms(meta.as_ref());
        let closes_at_ms = idle_close_ms
            .filter(|_| busy == 0)
            .zip(meta.as_ref())
            .map(|(limit, meta)| self.last_activity_ms(meta).saturating_add(limit));
        json!({
            "name": self.trunk(),
            "state": state,
            "purpose": meta.as_ref().map(|m| m.purpose.clone()).unwrap_or_default(),
            "origin": meta.as_ref().map(|m| json!({"trunk": m.origin_trunk, "tx": m.origin_tx})),
            "tip": self.store.tip().0,
            "green": verdict("green"),
            "green_full": verdict("green_full"),
            "green_kind": panel.as_ref().map(|p| p["green"]["kind"].clone()),
            "not_run": panel.as_ref().map(|p| p["green"]["not_run"].clone()),
            "blocked": panel.as_ref().map(|p| p["blocked"].clone()),
            "incident": panel.as_ref().and_then(|p| p["incident"]["id"].as_u64()),
            "created_by": meta.as_ref().and_then(|m| m.created_by.clone()),
            "created_ms": meta.as_ref().map(|m| m.created_unix_ms),
            "closed_ms": meta.as_ref().and_then(|m| m.closed_unix_ms),
            "closed_reason": meta.as_ref().and_then(|m| m.closed_reason.clone()),
            "grafted_to": meta.as_ref().and_then(|m| m.grafted_to.clone()),
            "keep": meta.as_ref().is_some_and(|m| m.keep) || self.trunk() == PRINCIPAL,
            "busy_folders": busy,
            "last_land_ms": last_land_ms,
            "idle_close_ms": idle_close_ms,
            "closes_at_ms": closes_at_ms,
        })
    }

    /// The `idle_close` that applies to this trunk, in milliseconds. `None` when it never closes by
    /// itself: `principal`, closed, `keep`, not named by `idle_close_for`, or `off`.
    fn idle_limit_ms(&self, meta: Option<&TrunkMeta>) -> Option<u64> {
        let meta = meta.filter(|m| m.is_open() && !m.keep)?;
        let cfg = self.family.get(PRINCIPAL)?.tip_config().ok()?;
        let named = match &cfg.trunks.idle_close_for {
            Some(patterns) => patterns.iter().any(|p| matches_pattern(&meta.name, p)),
            None => DEFAULT_IDLE_FOR
                .iter()
                .any(|p| matches_pattern(&meta.name, p)),
        };
        if !named {
            return None;
        }
        // `off`, or a text that is no duration, closes nothing.
        let limit = parse_duration(idle_close_of(&cfg.trunks, &meta.name)).ok()??;
        u64::try_from(limit.as_millis()).ok()
    }

    /// The last thing that entered this trunk (its birth counts).
    fn last_activity_ms(&self, meta: &TrunkMeta) -> u64 {
        self.store
            .record_head(self.store.tip())
            .map_or(meta.created_unix_ms, |r| {
                r.time_unix_ms.max(meta.created_unix_ms)
            })
    }

    /// What this trunk has not grafted into `dest`, as `trunks` reports it.
    fn pending_graft_json(&self, to: &str, dest: &Project) -> Value {
        let ranges = self.pending_graft(dest);
        json!({
            "to": to,
            "ranges": ranges.iter().map(|(a, b)| json!({"from": a, "to": b})).collect::<Vec<_>>(),
            "count": ranges.iter().map(|(a, b)| b - a + 1).sum::<u64>(),
        })
    }

    /// Where each change of this trunk was grafted.
    fn grafted_changes_json(&self) -> Value {
        json!(
            self.grafted_to_of(None)
                .into_iter()
                .map(|(t, tx, g)| json!({"trunk": t, "tx": tx, "from": g.from, "to": g.to, "exact": g.exact, "squash": g.squash}))
                .collect::<Vec<_>>()
        )
    }

    /// Closes this trunk: no more `land`, `start` or `sync`; reads keep working. The bound folders
    /// are freed. Idempotent.
    pub(crate) fn close_trunk(
        &self,
        root: &Project,
        reason: &str,
        grafted_to: Option<&str>,
        by: Option<&str>,
    ) -> Result<Value> {
        if self.trunk() == PRINCIPAL {
            return Err(JigError::invalid(
                msg!(es: "principal es el tronco del proyecto y no se cierra", en: "principal is the project’s trunk and cannot be closed").get(),
            ));
        }
        let mut meta = root.store.trunk_meta(self.trunk())?;
        if meta.is_open() {
            self.admit_writer()?;
            meta.closed_unix_ms = Some(now_ms());
            meta.closed_reason = Some(reason.to_string());
            meta.grafted_to = grafted_to.map(str::to_string);
            root.store.write_trunk_meta(&meta)?;
        }
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        let mut freed = Vec::new();
        // Each folder is freed the way `release` frees it (under its own lock, with a last photo), so a
        // `land` or `release` in flight never writes its card back over the freed one.
        for card in self.list_cards()? {
            if card.state != crate::card::FolderState::Busy || card.main {
                continue;
            }
            let one = self.with_folder(&card.id, |ctx| {
                if ctx.card.state != crate::card::FolderState::Busy {
                    return Ok(None);
                }
                let _ = ctx.photo("trunk_closed");
                let held =
                    json!({"folder": ctx.card.id, "agent": ctx.card.agent, "task": ctx.card.task});
                ctx.authorship_forget(None);
                ctx.card.free();
                ctx.save()?;
                ctx.drop_memory();
                Ok(Some(held))
            })?;
            freed.extend(one);
        }
        let row = self.trunk_row();
        root.emit(
            "trunk_closed",
            json!({"trunk": self.trunk(), "reason": reason, "grafted_to": grafted_to, "by": by, "freed_folders": freed.len()}),
        );
        Ok(json!({
            "trunk": self.trunk(),
            "closed": true,
            "reason": reason,
            "grafted_to": grafted_to,
            "freed_folders": freed,
            "row": row,
            "next": msg!(es: "las lecturas siguen; un tronco cerrado no se reabre: jig trunk create <nombre> --from <tronco>@<N> abre otro desde su punta", en: "reads still work; a closed trunk is not reopened: jig trunk create <name> --from <trunk>@<N> opens another from its tip").get(),
        }))
    }
}

impl Server {
    /// Every trunk instance of every project (not only `principal`), opening those still to open.
    pub fn all_instances(&self) -> Vec<Arc<Project>> {
        self.open_all();
        self.opened_instances()
    }

    /// The instances already open (see [`Server::opened_projects`]).
    pub(crate) fn opened_instances(&self) -> Vec<Arc<Project>> {
        let mut v: Vec<Arc<Project>> = self
            .projects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// The instance of `trunk` of `project`.
    pub fn trunk_project(&self, project: &str, trunk: &str) -> Result<Arc<Project>> {
        if trunk == PRINCIPAL {
            return self.project(project);
        }
        trunk::valid_name(trunk)?;
        let key = instance_key(project, trunk);
        self.project(&key).map_err(|e| {
            if e.code == ErrorCode::NotFound {
                let known = self
                    .project(project)
                    .map(|p| p.family.names().join(", "))
                    .unwrap_or_default();
                JigError::not_found(tr!(es: "el tronco {trunk} no existe en {project}; hay: {known}", en: "trunk {trunk} does not exist in {project}; there are: {known}"
                ))
                .with_details(json!({"next": "jig trunk list"}))
            } else {
                e
            }
        })
    }

    /// Opens an extra trunk, runs its recovery and makes the server serve it.
    pub(crate) fn attach_trunk(&self, root: &Arc<Project>, trunk: &str) -> Result<Arc<Project>> {
        let mut instance = root.open_trunk_instance(trunk)?;
        // Before anything else: the trunk is never served with less than the root is.
        instance.ext.hooks = root.ext.hooks.clone();
        instance.ext.policy = root.ext.policy;
        instance.ext.server_since_ms = root.ext.server_since_ms;
        instance.ext.unconfined = root.ext.unconfined;
        let (killed, abandoned, released) = self.recover_folders(&instance)?;
        self.log_event(json!({
            "event": "recovery",
            "project": root.name,
            "trunk": trunk,
            "tip": instance.store.tip().0,
            "truncated_bytes": instance.store.recovery().truncated_bytes,
            "abandoned_folders": abandoned,
            "released_reservations": released,
            "killed_command_groups": killed,
        }));
        instance.ext.set_activity(Arc::clone(&self.activity));
        let _ = instance.ext.runners.set(Arc::clone(&self.runners));
        instance.replan_limit.store(
            root.replan_limit.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        instance.land_max.store(
            root.land_max.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        let instance = Arc::new(instance);
        root.family.register(trunk, &instance);
        self.projects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(instance.name.clone(), Arc::clone(&instance));
        crate::verify::start_if_serving(&instance);
        crate::search::start_if_serving(&instance);
        Ok(instance)
    }

    /// `trunks(project)`: every trunk of the project with where it stands.
    pub(crate) fn trunks_op(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let root = self.project(name)?;
        let mut rows = vec![root.trunk_row()];
        let metas = root.store.trunk_metas()?;
        let mut open = 1;
        for meta in &metas {
            if let Ok(p) = self.trunk_project(name, &meta.name) {
                if meta.is_open() {
                    open += 1;
                }
                let mut row = p.trunk_row();
                // The trunk it was born from may be gone or broken: then there is nothing to say.
                row["pending_graft"] = self
                    .trunk_project(name, &meta.origin_trunk)
                    .map_or(Value::Null, |dest| {
                        p.pending_graft_json(&meta.origin_trunk, &dest)
                    });
                row["grafted_changes"] = p.grafted_changes_json();
                rows.push(row);
            }
        }
        let max = root.trunk_limit();
        let mut out = json!({
            "project": name,
            "trunks": rows,
            "open": open,
            "max": max,
            "next": msg!(es: "jig trunk show <nombre> trae el detalle; jig trunk create <nombre> --from principal@N --purpose \"…\" abre otro", en: "jig trunk show <name> gives the detail; jig trunk create <name> --from principal@N --purpose \"…\" opens another").get(),
        });
        if args.flag("plan") {
            out["first_trunk_copy"] = self.first_trunk_copy(&root)?;
        }
        // The detail of one trunk: what it still has to graft and what was already grafted.
        if let Some(wanted) = args.opt_str("name")? {
            let this = self.trunk_project(name, wanted)?;
            let to = args.opt_str("to")?.map(str::to_string).unwrap_or_else(|| {
                root.store
                    .trunk_meta(wanted)
                    .map_or_else(|_| PRINCIPAL.to_string(), |m| m.origin_trunk)
            });
            let dest = self.trunk_project(name, &to)?;
            let ranges = this.pending_graft(&dest);
            out["trunk_detail"] = this.trunk_row();
            out["pending_graft"] = this.pending_graft_json(&to, &dest);
            out["grafted_to"] = this.grafted_changes_json();
            out["next"] = json!(if ranges.is_empty() {
                tr!(es: "{wanted} no tiene nada pendiente de injertar en {to}; jig trunk close {wanted} --grafted-to {to} lo cierra", en: "{wanted} has nothing left to graft into {to}; jig trunk close {wanted} --grafted-to {to} closes it"
                )
            } else {
                tr!(es: "jig graft {wanted}@{}..{wanted}@{} \"motivo\" --squash (o sin --squash, cambio por cambio) desde una carpeta de {to}", en: "jig graft {wanted}@{}..{wanted}@{} \"reason\" --squash (or without --squash, change by change) from a folder of {to}",
                    ranges[0].0, ranges[0].1
                )
            });
        }
        Ok(out)
    }

    /// `trunk_create(project, name, origin, purpose, keep?, by?)`.
    pub(crate) fn trunk_create_op(&self, args: &Args<'_>) -> Result<Value> {
        let project_name = args.str("project")?;
        let root = self.project(project_name)?;
        let name = args.str("name")?.trim().to_string();
        trunk::valid_name(&name)?;
        if name == PRINCIPAL {
            return Err(JigError::invalid(
                msg!(es: "principal es el tronco del proyecto: elige otro nombre para el tronco nuevo", en: "principal is the project’s trunk: choose another name for the new one").get(),
            ));
        }
        let purpose = args.opt_str("purpose")?.map(str::trim).unwrap_or("");
        if purpose.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "un tronco tiene un propósito: pasa --purpose \"para qué sirve\"", en: "a trunk has a purpose: pass --purpose \"what it is for\"").get(),
            ));
        }
        let origin_text = args.opt_str("origin")?.unwrap_or("principal@tip");
        refuse_new_trunk(&root, project_name, &name)?;
        // Where it is born from: `tronco@N` (or `@N`, `tronco@tip`, `tronco@verde`).
        let r = TxRef::parse(origin_text).ok_or_else(|| {
            JigError::invalid(tr!(es: "origen inválido {origin_text:?}: escribe tronco@N (por ejemplo principal@50), @N o tronco@verde", en: "invalid origin {origin_text:?}: write trunk@N (for example principal@50), @N or trunk@verde"
            ))
        })?;
        let from_trunk = r.trunk.clone().unwrap_or_else(|| PRINCIPAL.to_string());
        let source = self.trunk_project(project_name, &from_trunk)?;
        let tx = match r.what.as_str() {
            "tip" => source.store.tip().0,
            w if w.bytes().all(|b| b.is_ascii_digit()) => w.parse().unwrap_or(0),
            w => source.resolve_marker(w)?,
        };
        if tx == 0 || tx > source.store.tip().0 {
            return Err(JigError::not_found(
                tr!(es: "{} no existe: el tronco {from_trunk} llega a @{}", en: "{} does not exist: trunk {from_trunk} goes up to @{}",
                    trunk::label(&from_trunk, tx),
                    source.store.tip().0
                ),
            ));
        }
        let born = source.store.record(TxId(tx))?;
        let by = caller::of(args)
            .map(|c| c.id)
            .or_else(|| args.opt_str("agent").ok().flatten().map(str::to_string));
        let manifest = root.store.read_manifest(&born.manifest)?;
        let record = TxRecord {
            by_verifier: false,
            id: TxId(1),
            parent: TxId(0),
            manifest: born.manifest,
            changes: jig_core::diff(&jig_types::Manifest::new(), &manifest),
            kind: TxKind::Origin,
            motive: purpose.to_string(),
            task: String::new(),
            author: Author {
                agent: by.clone().unwrap_or_else(|| "jig".into()),
                model: None,
                human: None,
                responsible: caller::responsible_of(args)?,
            },
            folder: None,
            time_unix_ms: now_ms(),
            dossier: Dossier {
                born_from: Some(BornFrom {
                    trunk: from_trunk.clone(),
                    tx,
                }),
                ..Dossier::default()
            },
        };
        let meta = TrunkMeta {
            name: name.clone(),
            purpose: purpose.to_string(),
            origin_trunk: from_trunk.clone(),
            origin_tx: tx,
            created_by: by.clone(),
            created_unix_ms: now_ms(),
            keep: args.flag("keep"),
            closed_unix_ms: None,
            closed_reason: None,
            grafted_to: None,
            warned_unix_ms: None,
        };
        // The first trunk turns the project into format 3: a full copy first, as a repack does. It is
        // taken before the creation lock (the store is only added to, so it is consistent while
        // changes keep entering).
        let backup = self.copy_before_first_trunk(&root)?;
        // One at a time: the limit and the name are checked again and the trunk created together.
        let _turn = lock(&CREATING_TRUNK);
        if root.is_retired() {
            return Err(JigError::not_found(
                tr!(es: "el proyecto {project_name} no existe", en: "project {project_name} does not exist"
                ),
            ));
        }
        refuse_new_trunk(&root, project_name, &name)?;
        // The way back to an older jigd without losing what entered since the copy.
        let saved = self
            .home
            .join("backups-before-trunks")
            .join(root.base_name())
            .join(format!("project-json-{}", now_ms()));
        let info_before = root
            .store
            .save_info_before_trunks(&saved)?
            .then(|| saved.to_string_lossy().into_owned());
        root.store.sync_blobs()?;
        root.store.create_trunk(&meta, &record)?;
        let instance = match self.attach_trunk(&root, &name) {
            Ok(i) => i,
            Err(e) => {
                lock(&self.broken).insert(instance_key(project_name, &name), e.clone());
                return Err(e);
            }
        };
        // A new trunk is judged by the rules of the one it comes from until it satisfies its own.
        if let Some(found) = source.in_force() {
            instance.update_state(|s| {
                s.rules = Some(found.base);
                s.raised = found.raised;
                s.rules_tx = Some(1);
            })?;
        }
        root.emit(
            "trunk_created",
            json!({"trunk": name, "origin": {"trunk": from_trunk, "tx": tx}, "purpose": purpose, "by": by}),
        );
        let row = instance.trunk_row();
        Ok(json!({
            "trunk": name,
            "created": true,
            "origin": {"trunk": from_trunk, "tx": tx},
            "tip": 1,
            "row": row,
            "backup": backup,
            "info_before": info_before,
            "next": tr!(es: "jig start \"tarea\" --trunk {name} abre una carpeta atada a este tronco; jig graft {name}@N --to {} lo lleva de vuelta", en: "jig start \"task\" --trunk {name} opens a folder tied to this trunk; jig graft {name}@N --to {} takes it back", from_trunk),
        }))
    }

    /// The full copy of a project that has no extra trunk yet; `None` when it already had one.
    fn copy_before_first_trunk(&self, root: &Project) -> Result<Option<String>> {
        // One copy at a time: they share the destination, whose lock refuses a second one.
        static COPYING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = lock(&COPYING);
        if root.store.has_had_trunks()? {
            return Ok(None);
        }
        let dest = self.home.join("backups-before-trunks");
        std::fs::create_dir_all(&dest)?;
        let key = (self.home.clone(), root.base_name().to_string());
        let (files, bytes) = self.blob_files_of(root.base_name());
        let progress = Arc::new(jig_store::BackupProgress::default());
        lock(&COPIES).insert(key.clone(), (files, bytes, Arc::clone(&progress)));
        let report = jig_store::backup_with_progress(
            &self.home,
            &dest,
            &jig_store::BackupOptions {
                projects: vec![root.base_name().to_string()],
                quick: true,
                keep: None,
                full: false,
            },
            Some(progress),
        );
        lock(&COPIES).remove(&key);
        Ok(Some(report?.dir.to_string_lossy().into_owned()))
    }

    fn blob_files_of(&self, project: &str) -> (u64, u64) {
        jig_store::blob_files(&self.home.join("projects").join(project))
    }

    /// What `trunks` says with `plan`: the copy the first trunk will take, and how far it is when it
    /// is running. `null` once the project has had a trunk.
    fn first_trunk_copy(&self, root: &Project) -> Result<Value> {
        if root.store.has_had_trunks()? {
            return Ok(Value::Null);
        }
        let key = (self.home.clone(), root.base_name().to_string());
        let running = lock(&COPIES).get(&key).cloned();
        Ok(match running {
            Some((files, bytes, p)) => json!({
                "files": files,
                "bytes": bytes,
                "copied": p.files.load(Ordering::Relaxed),
                "manifests": p.manifests.load(Ordering::Relaxed),
                "manifests_checked": p.manifests_checked.load(Ordering::Relaxed),
            }),
            None => {
                let (files, bytes) = self.blob_files_of(root.base_name());
                json!({"files": files, "bytes": bytes})
            }
        })
    }

    /// `trunk_close(project, name, grafted_to?, reason?, by?)`.
    pub(crate) fn trunk_close_op(&self, args: &Args<'_>) -> Result<Value> {
        let project_name = args.str("project")?;
        let root = self.project(project_name)?;
        let name = args.str("name")?;
        let target = self.trunk_project(project_name, name)?;
        // Closing what is closed is an error, not a second success.
        target.ensure_open()?;
        let grafted = args.opt_str("grafted_to")?;
        if let Some(g) = grafted {
            // The trunk it was grafted to must exist.
            self.trunk_project(project_name, g)?;
        }
        let by = caller::of(args).map(|c| c.id);
        let reason =
            args.opt_str("reason")?
                .unwrap_or(if grafted.is_some() { "grafted" } else { "done" });
        target.close_trunk(&root, reason, grafted, by.as_deref())
    }

    /// Closes the trunks nobody has worked on for `idle_close` (once in a while; cheap when there is none).
    pub(crate) fn close_idle_trunks_if_due(&self) {
        {
            let mut last = lock(&self.last_idle_check);
            if last.elapsed() < idle_check_every() {
                return;
            }
            *last = std::time::Instant::now();
        }
        self.close_idle_trunks(now_ms());
    }

    /// The pass of [`Server::close_idle_trunks_if_due`] at a given time (tests set the clock).
    pub(crate) fn close_idle_trunks(&self, now: u64) -> Vec<String> {
        // Closed by the server: never with the identity of whoever's request came along.
        let _daemon = crate::writer::Writer::default().enter();
        let mut closed = Vec::new();
        for root in self.opened_projects() {
            let Ok(metas) = root.store.trunk_metas() else {
                continue;
            };
            for meta in metas {
                let Ok(instance) = self.trunk_project(&root.name, &meta.name) else {
                    continue;
                };
                let Some(limit_ms) = instance.idle_limit_ms(Some(&meta)) else {
                    continue;
                };
                // A folder tied to the trunk is work in progress.
                let busy = instance
                    .list_cards()
                    .map(|c| c.iter().any(|c| c.state != crate::card::FolderState::Free))
                    .unwrap_or(true);
                if busy {
                    continue;
                }
                let idle = now.saturating_sub(instance.last_activity_ms(&meta));
                if idle >= limit_ms {
                    if instance
                        .close_trunk(&root, "idle", None, Some("jigd"))
                        .is_ok()
                    {
                        closed.push(format!("{}:{}", root.name, meta.name));
                    }
                } else if idle * 4 >= limit_ms * 3 && meta.warned_unix_ms.is_none() {
                    let mut warned = meta.clone();
                    warned.warned_unix_ms = Some(now);
                    if root.store.write_trunk_meta(&warned).is_ok() {
                        root.emit(
                            "trunk_idle_warning",
                            json!({"trunk": meta.name, "idle_ms": idle, "closes_in_ms": limit_ms - idle}),
                        );
                    }
                }
            }
        }
        closed
    }
}

impl Project {
    /// `[trunks] max` of the tip of this project (open trunks, `principal` included).
    pub(crate) fn trunk_limit(&self) -> usize {
        self.tip_config()
            .ok()
            .and_then(|c| c.trunks.max)
            .unwrap_or(DEFAULT_MAX_TRUNKS)
            .max(1)
    }
}

/// Operations about the project as a whole or about the trunks themselves: a `trunk` argument means
/// nothing to them (or is theirs to read), so the request is not pointed at an instance.
const NOT_ROUTED: [&str; 39] = [
    // Jobs come only from the main trunk, and the operations say so.
    "task_list",
    "job_submit",
    "job_status",
    "job_cancel",
    "git_bundle_put",
    "git_bundle_apply",
    "history_base",
    "push_state",
    "history_missing",
    "history_put",
    "history_pack",
    "history_apply",
    "push_apply",
    "push_unlink",
    "notices",
    "notice_claim",
    "notice_close",
    "ping",
    "projects",
    "health",
    "import",
    "git_import",
    "gc",
    "dash",
    "project_copy",
    "derivatives",
    "project_info",
    "project_access",
    "project_server_exec",
    "project_quota",
    "project_create",
    "project_delete",
    "import_status",
    "trunks",
    "trunk_create",
    "trunk_close",
    // Their `trunk` is what they freeze, not where the request goes.
    "freeze_set",
    "freeze_remove",
    "freezes",
];

/// What routing a request to a trunk came to.
pub(crate) struct Routed {
    /// The arguments with `project` pointing at the instance and the trunk taken out of the references.
    pub args: Option<Value>,
    /// For `diff` between two trunks: `(from, to)` as `(trunk, tx text)`.
    pub across: Option<((String, String), (String, String))>,
}

impl Server {
    /// Reads the trunk a request is about, from its `trunk` argument or from references written as
    /// `v1@12`, and points `project` at the instance that serves it. A request that names no trunk,
    /// or the first one, is left exactly as it came.
    pub(crate) fn route_trunk(&self, op: &str, args: &Args<'_>) -> Result<Routed> {
        let none = Routed {
            args: None,
            across: None,
        };
        let Some(map) = args.0.as_object() else {
            return Ok(none);
        };
        if let Some(p) = map.get("project").and_then(Value::as_str)
            && p.contains('~')
        {
            return Err(JigError::invalid(
                tr!(es: "el proyecto {p} no existe: un tronco se nombra con trunk (project + trunk), no dentro del nombre del proyecto", en: "project {p} does not exist: a trunk is named with trunk (project + trunk), not inside the project name"
                ),
            ));
        }
        if NOT_ROUTED.contains(&op) {
            return Ok(none);
        }
        let explicit = args
            .opt_str("trunk")?
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if op == "approvals" && args.flag("all_trunks") && explicit.is_some() {
            return Err(JigError::invalid(
                msg!(es: "approvals: 'trunk' no va con 'all_trunks'", en: "approvals: 'trunk' does not go with 'all_trunks'").get(),
            ));
        }
        // Every reference may be written `trunk@N`; take the trunk out and remember it.
        let mut out = map.clone();
        let mut named: Vec<(String, String)> = Vec::new(); // (key, trunk)
        let mut parts_by_key: BTreeMap<String, Vec<(Option<String>, String)>> = BTreeMap::new();
        for key in crate::markers_ops::REF_KEYS {
            if !crate::markers_ops::is_ref_key(op, key) {
                continue;
            }
            let Some(text) = map.get(key).and_then(Value::as_str) else {
                continue;
            };
            let mut parts = Vec::new();
            for part in text.split("..") {
                let p = part.trim();
                match TxRef::parse(p).filter(|r| r.trunk.is_some()) {
                    Some(r) => {
                        let t = r.trunk.clone().unwrap_or_default();
                        named.push((key.to_string(), t.clone()));
                        parts.push((Some(t), format!("@{}", r.what)));
                    }
                    None => parts.push((None, part.to_string())),
                }
            }
            parts_by_key.insert(key.to_string(), parts);
        }
        let mut trunks: Vec<String> = named.iter().map(|(_, t)| t.clone()).collect();
        trunks.extend(explicit.map(str::to_string));
        trunks.sort();
        trunks.dedup();
        if trunks.is_empty() {
            return Ok(none);
        }
        // `diff` compares trees, not history: it may span two trunks (`principal@70..v1@12`).
        if trunks.len() > 1 {
            let range = parts_by_key.get("tx").filter(|p| p.len() == 2);
            if op == "diff"
                && explicit.is_none()
                && let Some(parts) = range
                && let (Some(a), Some(b)) = (&parts[0].0, &parts[1].0)
                && named.iter().all(|(k, _)| k == "tx")
            {
                return Ok(Routed {
                    args: None,
                    across: Some((
                        (a.clone(), parts[0].1.clone()),
                        (b.clone(), parts[1].1.clone()),
                    )),
                });
            }
            return Err(JigError::invalid(
                tr!(es: "la petición nombra varios troncos ({}): una consulta toca un solo tronco (diff admite rangos entre troncos, por ejemplo principal@70..v1@12)", en: "the request names several trunks ({}): a query touches a single trunk (diff accepts ranges between trunks, for example principal@70..v1@12)",
                    trunks.join(", ")
                ),
            ));
        }
        let trunk = trunks.remove(0);
        // A range like `v1@10..20` names the trunk once for the whole range.
        for (key, parts) in &parts_by_key {
            if !parts.iter().any(|(t, _)| t.is_some()) {
                continue;
            }
            let joined = parts
                .iter()
                .map(|(_, p)| p.as_str())
                .collect::<Vec<_>>()
                .join("..");
            // `from`, `to`, `before` and `after` of `log` are numbers; the others read `@N`.
            let value = if matches!(key.as_str(), "from" | "to" | "before" | "after")
                && !joined.contains("..")
                && joined
                    .trim_start_matches('@')
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            {
                json!(joined.trim_start_matches('@').parse::<u64>().unwrap_or(0))
            } else {
                json!(joined)
            };
            out.insert(key.clone(), value);
        }
        out.remove("trunk");
        if trunk == PRINCIPAL {
            return Ok(Routed {
                args: Some(Value::Object(out)),
                across: None,
            });
        }
        let project = match map.get("project").and_then(Value::as_str) {
            Some(p) => p.to_string(),
            None => {
                // A folder ties the request to its own trunk.
                if let Some(folder) = map.get("folder").and_then(Value::as_str) {
                    let f = self.folder_project(folder)?;
                    if f.trunk() != trunk {
                        return Err(JigError::invalid(
                            tr!(es: "la carpeta {folder} es del tronco {}, no de {trunk}", en: "folder {folder} belongs to trunk {}, not {trunk}",
                                f.trunk()
                            ),
                        ));
                    }
                    return Ok(Routed {
                        args: Some(Value::Object(out)),
                        across: None,
                    });
                }
                return Err(JigError::missing_argument("project"));
            }
        };
        self.copy_server_trunk(&project, &trunk)?;
        let instance = self.trunk_project(&project, &trunk)?;
        out.insert("project".into(), json!(instance.name));
        Ok(Routed {
            args: Some(Value::Object(out)),
            across: None,
        })
    }

    /// What every answer about a project says of its trunk: `trunk`, and `project` as the project's
    /// own name rather than the key of the instance that served it.
    pub(crate) fn mark_trunk(&self, op: &str, ctx: Option<&Arc<Project>>, result: &mut Value) {
        // An import makes the project: it has no trunk yet, and its replay (from the journal) says none.
        if matches!(
            op,
            "trunks"
                | "trunk_create"
                | "trunk_close"
                | "freeze_set"
                | "freeze_remove"
                | "freezes"
                | "import"
                | "git_import"
                | "git_bundle_put"
                | "git_bundle_apply"
                | "history_missing"
                | "history_put"
                | "history_pack"
                | "history_apply"
                | "push_apply"
                | "project_create"
                | "project_delete"
                | "import_status"
        ) {
            return;
        }
        let (Some(p), Some(map)) = (ctx, result.as_object_mut()) else {
            return;
        };
        if map.get("project").and_then(Value::as_str) == Some(p.name.as_str()) {
            map.insert("project".into(), json!(p.base_name()));
        }
        // A list across trunks names the trunk of each item, not one for the answer.
        if op == "approvals" && map.contains_key("all_trunks") {
            return;
        }
        // The verifier's health view already uses `trunk` as an object in some answers (start, land…).
        // `folders` is read by programs: there `trunk` is that object or absent, never the name.
        if map.get("trunk").is_some_and(Value::is_object) || op == "folders" {
            map.entry("trunk_name").or_insert_with(|| json!(p.trunk()));
        } else {
            map.entry("trunk").or_insert_with(|| json!(p.trunk()));
        }
    }
}

/// The turns of the verifiers of every trunk of the server: at most one looks at a tip (and so runs a
/// battery) at a time, and when several wait the first trunk goes first, then maintenance trunks, then
/// proposals (P1 §5.3: one heavy battery at a time on the machine, as `docs/COMO-TRABAJAR.md` asks).
pub(crate) struct HeavyTurn(());

struct Heavy {
    state: std::sync::Mutex<HeavyState>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct HeavyState {
    busy: bool,
    /// How many wait at each rank (0 first trunk, 1 maintenance, 2 proposals).
    waiting: [usize; 3],
}

static HEAVY: Heavy = Heavy {
    state: std::sync::Mutex::new(HeavyState {
        busy: false,
        waiting: [0; 3],
    }),
    changed: std::sync::Condvar::new(),
};

/// How urgent the verification of a trunk is: 0 the first trunk, 2 proposals and outside work, 1 the rest.
pub(crate) fn rank_of(trunk: &str) -> usize {
    if trunk == PRINCIPAL {
        0
    } else if matches_pattern(trunk, "propuesta/*") || matches_pattern(trunk, "external") {
        2
    } else {
        1
    }
}

impl HeavyTurn {
    /// Waits for the turn of a trunk of this rank.
    pub(crate) fn wait(rank: usize) -> HeavyTurn {
        let mut st = HEAVY.state.lock().unwrap_or_else(|e| e.into_inner());
        st.waiting[rank] += 1;
        while st.busy || st.waiting[..rank].iter().any(|n| *n > 0) {
            st = HEAVY.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.waiting[rank] -= 1;
        st.busy = true;
        HELD.set(Some(rank));
        HeavyTurn(())
    }

    /// Gives this thread's turn away while it only waits for someone else's machine; it takes it back
    /// when the guard goes. Nothing when the thread holds no turn.
    pub(crate) fn pause() -> Paused {
        let rank = HELD.take();
        let room = rank.map(|_| {
            release();
            crate::background::widen(crate::background::Lane::Verify)
        });
        Paused(rank, room)
    }
}

thread_local! {
    /// The rank of the turn this thread holds.
    static HELD: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The turn given away, and the room for another verifier to use it.
pub(crate) struct Paused(Option<usize>, Option<crate::background::Wider>);

impl Drop for Paused {
    fn drop(&mut self) {
        self.1.take();
        if let Some(rank) = self.0 {
            // The turn lives on in the guard the thread already has: this one must not release it.
            std::mem::forget(HeavyTurn::wait(rank));
        }
    }
}

fn release() {
    let mut st = HEAVY.state.lock().unwrap_or_else(|e| e.into_inner());
    st.busy = false;
    drop(st);
    HEAVY.changed.notify_all();
}

impl Drop for HeavyTurn {
    fn drop(&mut self) {
        if HELD.take().is_some() {
            release();
        }
    }
}

impl Server {
    /// `diff` between trees of two trunks (`principal@70..v1@12`): trees are compared, not histories.
    pub(crate) fn diff_across(
        &self,
        args: &Args<'_>,
        from: (&String, &String),
        to: (&String, &String),
    ) -> Result<Value> {
        let project_name = args.str("project")?;
        let side = |(trunk, text): (&String, &String)| -> Result<(Arc<Project>, TxId)> {
            let p = self.trunk_project(project_name, trunk)?;
            let what = text.trim().trim_start_matches('@');
            let tx = if what.is_empty() || what == "tip" || what == "tip.." {
                p.store.tip().0
            } else if what.bytes().all(|b| b.is_ascii_digit()) {
                what.parse().unwrap_or(0)
            } else {
                p.resolve_marker(what)?
            };
            if tx > p.store.tip().0 {
                return Err(JigError::not_found(
                    tr!(es: "{} no existe: el tronco {trunk} llega a @{}", en: "{} does not exist: trunk {trunk} goes up to @{}",
                        trunk::label(trunk, tx),
                        p.store.tip().0
                    ),
                ));
            }
            Ok((p, TxId(tx)))
        };
        let (pa, a) = side(from)?;
        let (pb, b) = side(to)?;
        let changes = jig_core::diff(&pa.store.manifest(a)?, &pb.store.manifest(b)?);
        let label = json!({
            "kind": "range",
            "from": {"trunk": pa.trunk(), "tx": a.0},
            "to": {"trunk": pb.trunk(), "tx": b.0},
        });
        let mut out = pb.diff_of(
            label,
            &changes,
            args.opt_str("path")?,
            crate::diffs::DiffOpts::from_args(args)?,
        );
        if let Some(map) = out.as_object_mut() {
            map.insert("project".into(), json!(project_name));
            map.insert("trunk".into(), json!(pb.trunk()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_keys_never_collide_with_a_project_name() {
        assert_eq!(instance_key("jig", "principal"), "jig");
        assert_eq!(instance_key("jig", "v1"), "jig~v1");
        assert_eq!(
            instance_key("jig", "propuesta/ana-1"),
            "jig~propuesta+ana-1"
        );
        assert_eq!(base_of("jig~propuesta+ana-1"), "jig");
        assert_eq!(base_of("jig"), "jig");
    }

    #[test]
    fn durations_read_units_and_off() {
        assert_eq!(
            parse_duration("14d").unwrap().unwrap().as_secs(),
            14 * 86_400
        );
        assert_eq!(parse_duration("90m").unwrap().unwrap().as_secs(), 5_400);
        assert_eq!(parse_duration("2s").unwrap().unwrap().as_secs(), 2);
        assert!(parse_duration("off").unwrap().is_none());
        assert!(parse_duration("14").is_err());
        assert!(parse_duration("xd").is_err());
    }

    #[test]
    fn patterns_are_exact_or_a_prefix() {
        assert!(matches_pattern("external", "external"));
        assert!(matches_pattern("propuesta/ana-1", "propuesta/*"));
        assert!(!matches_pattern("v1", "propuesta/*"));
        assert!(!matches_pattern("externals", "external"));
    }
}

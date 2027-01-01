//! Folder operations: `start`, `photo`, `sync`, `resolve`, `undo`, `discard`, `release`, `test_result`, `status`, `folders`.

// lang:file

use jig_core::{FolderAction, Take, diff, draft, merge_files, resolve, sync_plan};
use jig_scan::{ApplyOutcome, clone_tree};
use jig_types::limits::{AGENT_PART_MAX, AGENT_PATH_MAX};
use jig_types::{ChangeOp, ErrorCode, JigError, Manifest, PhotoId, RelPath, TxId, name_key};
use jig_types::{msg, tr};
use serde_json::{Value, json};
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::card::{FolderCard, FolderState, PhotoRecord};
use crate::config::{MAX_FOLDERS, ProjectConfig};
use crate::ledger::{self, LedgerEntry};
use crate::project::{FolderCtx, Project, TipState};
use crate::rulemerge::{MergeKit, draft_config, joined_list, renumbered_list};
use crate::usage::refused_for_room;
use crate::util::{Result, busy, change_list, change_summary, lock, now_ms};

const DRAFTS_KEPT: usize = 1024;

/// How many files of the draft the refusal of a `release` names in its message.
const UNLANDED_NAMED: usize = 10;

/// Whether `e` says that the disk has no room left.
fn no_room(e: &JigError) -> bool {
    e.details["reason"] == "disk_full"
}

/// The first of `changes`, by name.
fn named_of(changes: &[&jig_types::Change]) -> String {
    let named: Vec<&str> = changes
        .iter()
        .take(UNLANDED_NAMED)
        .map(|c| c.path.as_str())
        .collect();
    let more = match changes.len() - named.len() {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    format!("{}{more}", named.join(", "))
}

/// `release` without `discard` of a draft that there is no room to keep.
fn unkept(folder: &str, held: &[&jig_types::Change]) -> JigError {
    let (count, names) = (held.len(), named_of(held));
    JigError::new(
        ErrorCode::Unlanded,
        tr!(es: "no se soltó {folder}: tiene cambios sin entrar (archivos: {count}; {names}) y no queda sitio en el disco para guardarlos en una foto. Libera espacio y repite, o, si ya no los quieres, jig release --discard, que los borra junto con la carpeta", en: "{folder} was not released: it has changes not landed (files: {count}; {names}) and the disk has no room to keep them in a snapshot. Free some space and try again or, if you no longer want them, jig release --discard, which deletes them with the folder"),
    )
    .with_details(json!({"reason": "disk_full", "total": count}))
}

/// The draft that went with a folder deleted for room.
fn lost(held: &[&jig_types::Change]) -> String {
    if held.is_empty() {
        return msg!(es: "no quedaba sitio en el disco: la carpeta se borró para hacerlo; no tenía cambios sin entrar", en: "the disk was full: the folder was deleted to make room; it had nothing left to land").get().into();
    }
    let (count, names) = (held.len(), named_of(held));
    tr!(es: "no quedaba sitio en el disco: la carpeta se borró, y su borrador no se pudo guardar en una foto y ya no está (archivos: {count}; {names})", en: "the disk was full: the folder was deleted, and its draft could not be kept in a snapshot and is gone (files: {count}; {names})")
}

/// The reason and the paths of the `land` a folder of a copy saved for its server and has no answer
/// for.
fn waiting_land(folder: &std::path::Path) -> Option<(String, Vec<String>)> {
    let bytes = std::fs::read(folder.join(".jig/pending.json")).ok()?;
    let saved: Value = serde_json::from_slice(&bytes).ok()?;
    let motive = saved["args"]["motive"].as_str().unwrap_or_default();
    let motive = motive.lines().next().unwrap_or_default().to_string();
    let files = (saved["args"]["files"].as_array().into_iter().flatten())
        .filter_map(|f| f["path"].as_str().map(str::to_string))
        .collect();
    Some((motive, files))
}

/// `release` of a folder with a `land` still unanswered: letting go would forget it.
fn would_drop(folder: &str, motive: &str, files: &[String]) -> JigError {
    let count = files.len();
    let named: Vec<&str> = (files.iter().take(UNLANDED_NAMED))
        .map(String::as_str)
        .collect();
    let more = match count - named.len() {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    let names = format!("{}{more}", named.join(", "));
    JigError::new(
        ErrorCode::Unlanded,
        tr!(es: "no se soltó {folder}: tiene un envío pendiente sin respuesta «{motive}» (archivos: {count}; {names}). Soltarla lo olvidaría sin saber si entró. Con conexión, jig land \"por qué\" lo cierra; si de verdad quieres perderlo, jig release --discard --drop-pending", en: "{folder} was not released: a land is still waiting for its answer “{motive}” (files: {count}; {names}). Releasing would forget it without knowing whether it landed. With a connection, jig land \"why\" closes it; if you really want to lose it, jig release --discard --drop-pending"),
    )
    .with_details(json!({"reason": "pending_land", "motive": motive, "files": files,
        "next": "jig land"}))
}

/// `release` of a folder with `land`s queued: says what would be lost.
fn would_drop_queue(folder: &str, waiting: &[Value]) -> JigError {
    let listed = waiting
        .iter()
        .map(|q| {
            let files: Vec<&str> = (q["files"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .collect();
            let named: Vec<&str> = files.iter().take(UNLANDED_NAMED).copied().collect();
            let more = match files.len() - named.len() {
                0 => String::new(),
                n => tr!(es: " y {n} más", en: " and {n} more"),
            };
            let (local, motive) = (
                q["local"].as_str().unwrap_or_default(),
                q["motive"].as_str().unwrap_or_default(),
            );
            let named = named.join(", ");
            tr!(es: "{local} «{motive}» ({named}{more})", en: "{local} “{motive}” ({named}{more})")
        })
        .collect::<Vec<_>>()
        .join("; ");
    JigError::new(
        ErrorCode::Unlanded,
        tr!(es: "no se soltó {folder}: tiene lands en cola que no están en el tronco: {listed}. Con conexión se envían solos (jig status); si de verdad quieres perderlos, jig release --discard --drop-pending", en: "{folder} was not released: it has queued lands that are not in the trunk: {listed}. With a connection they are sent by themselves (jig status); if you really want to lose them, jig release --discard --drop-pending"),
    )
    .with_details(json!({"reason": "pending_land", "queued": waiting, "next": "jig status"}))
}

/// Not even the card of a released folder could be written.
fn still_full(folder: &str, deleted: bool, discard: bool) -> JigError {
    let message = match (deleted, discard) {
        (true, _) => {
            tr!(es: "{folder} sigue a tu nombre: sus archivos ya se borraron, pero ni así queda sitio en el disco para anotarlo. Libera espacio y repite jig release --discard", en: "{folder} is still in your name: its files were deleted, but the disk still has no room to note it. Free some space and run jig release --discard again")
        }
        (false, true) => {
            tr!(es: "no se soltó {folder}: no queda sitio en el disco para anotarlo. Libera espacio y repite", en: "{folder} was not released: the disk has no room to note it. Free some space and try again")
        }
        (false, false) => {
            tr!(es: "no se soltó {folder}: no queda sitio en el disco para anotarlo. Libera espacio y repite, o jig release --discard, que además borra la carpeta y hace sitio", en: "{folder} was not released: the disk has no room to note it. Free some space and try again, or jig release --discard, which also deletes the folder and makes room")
        }
    };
    JigError::new(ErrorCode::Io, message).with_details(json!({"reason": "disk_full"}))
}

fn unlanded(
    folder: &str,
    photo: u64,
    held: &[&jig_types::Change],
    draft: &[jig_types::Change],
    no_land: Option<Value>,
) -> JigError {
    // Where nothing can land, what is offered is to propose it.
    let said = json!({ "no_land": no_land });
    let propose = jig_types::refusal::propose_step(&said);
    let then = match &propose {
        Some(step) => tr!(es: "Si ya no los quieres, jig release --discard; si no, {step}", en: "If you no longer want them, jig release --discard; otherwise {step}"),
        None => msg!(es: "Éntralos con jig land \"por qué\" o, si ya no los quieres, jig release --discard", en: "Land them with jig land \"why\" or, if you no longer want them, jig release --discard").get().to_string(),
    };
    let next = propose.unwrap_or_else(|| {
        msg!(es: "jig land \"por qué\" o jig release --discard", en: "jig land \"why\" or jig release --discard")
            .get()
            .to_string()
    });
    let named: Vec<&str> = held
        .iter()
        .take(UNLANDED_NAMED)
        .map(|c| c.path.as_str())
        .collect();
    let more = match held.len() - named.len() {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    JigError::new(
        ErrorCode::Unlanded,
        tr!(es: "no se soltó {folder}: tiene {} sin entrar ({}{more}; guardados en la foto {photo}). {then}", en: "{folder} was not released: it has {} not landed ({}{more}; kept in snapshot {photo}). {then}",
            match held.len() {
                1 => msg!(es: "1 archivo", en: "1 file").get().to_string(),
                n => tr!(es: "{n} archivos", en: "{n} files"),
            },
            named.join(", ")
        ),
    )
    .with_details(json!({
        "reason": "unlanded",
        "folder": folder,
        "photo": photo,
        "unlanded": change_summary(draft, LIST_CAP),
        "next": next,
        "no_land": said["no_land"],
    }))
}

/// How many times a `start` re-plans when the folder it chose disappears or changes under it.
pub(crate) const START_ATTEMPTS: usize = 5;

/// What a new folder's rules say about the tree put into it.
pub(crate) const FOLDER_RULES: crate::tree_cache::Rules = crate::tree_cache::Rules {
    writable: jig_scan::check_writable,
    leaves_out: |folder, tree| Ok(!jig_scan::ignored_among(folder, tree.entries.keys())?.is_empty()),
};

/// A root-level `nota*.md|txt` or `note*.md|txt`: the file agents write their `land` notes in.
pub(crate) fn is_scratch_notes(path: &str) -> bool {
    if path.contains('/') {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    (lower.starts_with("nota") || lower.starts_with("note"))
        && (lower.ends_with(".md") || lower.ends_with(".txt"))
}

/// How many paths a response lists before it only counts.
const LIST_CAP: usize = 50;

/// The error of a `relocate` or `setup` command that failed or ran out of time.
fn prepare_failure(
    name: &str,
    out: &crate::run::CommandOutcome,
    limit: std::time::Duration,
) -> JigError {
    if out.timed_out {
        JigError::internal(
            tr!(es: "el comando {name} superó el límite de {} s y se detuvo: {}", en: "the {name} command ran past the {} s limit and was stopped: {}",
                limit.as_secs(),
                out.output
            ),
        )
    } else {
        JigError::internal(
            tr!(es: "el comando {name} falló con código {}: {}", en: "the {name} command failed with code {}: {}",
                out.exit_code, out.output
            ),
        )
    }
}

/// How a `start` obtained its folder.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    Existing,
    Reused,
    Created,
}

/// What a `start` is for.
pub(crate) struct Assignee<'a> {
    pub(crate) task: &'a str,
    pub(crate) agent: &'a str,
    pub(crate) explicit: bool,
    pub(crate) model: Option<&'a str>,
    pub(crate) human: Option<&'a str>,
    pub(crate) responsible: Option<&'a jig_types::Responsible>,
    /// The folder is for one request of the server's (see `FolderCard::for_request_ms`).
    pub(crate) for_request: bool,
}

/// `tree` without what is under the second spelling of each pair.
fn one_of_each(tree: &Manifest) -> Manifest {
    let mut out = tree.clone();
    for (_, second) in jig_types::same_key_pairs(tree.entries.keys()) {
        out.entries.retain(|p, _| {
            p.as_str()
                .strip_prefix(second)
                .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('/'))
        });
    }
    out
}

impl Assignee<'_> {
    fn write_to(&self, card: &mut FolderCard) {
        card.task = Some(self.task.to_string());
        card.agent = Some(self.agent.to_string());
        card.model = self.model.map(str::to_string);
        card.human = self.human.map(str::to_string);
        card.responsible = self.responsible.cloned();
        card.agent_explicit = self.explicit;
        card.task_started_ms = Some(now_ms());
        card.for_request_ms = self.for_request.then(now_ms);
    }
}

/// The folder a `start` reserved.
pub(crate) enum Reserved {
    /// A folder already doing this task for this agent (any state but free).
    Existing(String),
    /// A free folder, now `assigning`.
    Reused(String),
    /// A new folder, `creating`, at this path.
    Created(String, std::path::PathBuf),
}

impl Origin {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Origin::Existing => "existing",
            Origin::Reused => "reused",
            Origin::Created => "created",
        }
    }
}

impl FolderCtx<'_> {
    pub(crate) fn require_busy(&self) -> Result<()> {
        if self.card.state == FolderState::Busy {
            Ok(())
        } else {
            Err(JigError::invalid(tr!(es: "la carpeta {} no tiene una tarea activa; usa jig start", en: "folder {} has no active task; use jig start",
                self.card.id
            ))
            .with_next(msg!(es: "jig start \"tarea\"", en: "jig start \"task\"").get()))
        }
    }

    /// Records the model and the person the caller declares (what is not given stays as it was).
    pub(crate) fn declare(&mut self, model: Option<&str>, human: Option<&str>) -> Result<()> {
        let (model, human) = (model.map(str::to_string), human.map(str::to_string));
        if (model.is_some() && model != self.card.model)
            || (human.is_some() && human != self.card.human)
        {
            if model.is_some() {
                self.card.model = model;
            }
            if human.is_some() {
                self.card.human = human;
            }
            self.save()?;
        }
        Ok(())
    }

    /// Records the party answerable for the agent (what is not given stays as it was, P13).
    pub(crate) fn declare_responsible(
        &mut self,
        responsible: Option<jig_types::Responsible>,
    ) -> Result<()> {
        if let Some(r) = responsible
            && self.card.responsible.as_ref() != Some(&r)
        {
            self.card.responsible = Some(r);
            self.save()?;
        }
        Ok(())
    }

    /// Whether the folder already does this task for this agent.
    fn is_for(&self, who: &Assignee<'_>) -> bool {
        let c = &self.card;
        c.state == FolderState::Busy
            && c.agent_explicit
            && c.task.as_deref() == Some(who.task)
            && c.agent.as_deref() == Some(who.agent)
    }

    /// The report of a `start` repeated for the folder that already has this task and agent.
    fn existing_report(&self, who: &Assignee<'_>) -> Result<Option<Value>> {
        if self.is_for(who) {
            self.start_report(Origin::Existing).map(Some)
        } else {
            Ok(None)
        }
    }

    /// The stored response of an earlier `resolve` with this request id, when the folder still shows
    /// that resolution (its base for the path is the trunk entry the resolution recorded).
    fn replay_resolve(
        &self,
        request_id: &str,
        path: &RelPath,
        take_name: &str,
    ) -> Result<Option<Value>> {
        let Some(entry) = ledger::lookup(&self.p.home, request_id)? else {
            return Ok(None);
        };
        let Some(check) = entry.check.as_ref().filter(|_| entry.op == "resolve") else {
            return Ok(None);
        };
        let recorded: Option<jig_types::Entry> = check
            .get("entry")
            .filter(|e| !e.is_null())
            .and_then(|e| serde_json::from_value(e.clone()).ok());
        let wanted_take = take_name;
        let same_request = check.get("path").and_then(Value::as_str) == Some(path.as_str())
            && entry.response.get("take").and_then(Value::as_str) == Some(wanted_take)
            && entry.response.get("folder").and_then(Value::as_str) == Some(self.card.id.as_str());
        let applied = self.base()?.get(path).copied() == recorded;
        Ok((same_request && applied).then_some(entry.response))
    }

    pub(crate) fn assign(&mut self) {
        self.card.state = FolderState::Busy;
        self.card.landed_tx = 0;
    }

    /// Safety photo, then brings the folder to the trunk tip; the task was reserved in the card.
    /// Refuses what would set aside, empty or refill a folder, for the person's own.
    fn refuse_main(&self) -> Result<()> {
        match self.card.main {
            true => Err(crate::main_folder::not_released()),
            false => Ok(()),
        }
    }

    pub(crate) fn reset_for(&mut self) -> Result<()> {
        self.refuse_main()?;
        let path = self.path();
        std::fs::create_dir_all(&path)?;
        let photo = match self.photo("start") {
            Ok(photo) => photo,
            // A draft released without being saved: it does not fit, so it is moved aside.
            Err(e) if refused_for_room(&e) => {
                let aside = path.with_file_name(format!("{}.unsaved-{}", self.card.id, now_ms()));
                std::fs::rename(&path, aside)?;
                std::fs::create_dir_all(&path)?;
                self.forget_scan();
                self.photo("start")?
            }
            Err(e) => return Err(e),
        };
        let (tip, tip_manifest, cfg) = self.p.tip_state()?;
        self.rebase_apply(&photo.manifest, &tip_manifest, &tip_manifest, tip)?;
        self.catch_up_to_tip()?;
        self.assign();
        self.write_env_files(&cfg)?;
        self.write_ignore(&cfg, &tip_manifest)?;
        self.install_kit(&cfg, &tip_manifest);
        self.save()
    }

    /// The newest photo that shows anything (a folder emptied by hand and then photographed shows
    /// nothing) when it holds work that has not entered, with the number of files of that work.
    fn lost_work(&self) -> Result<Option<(PhotoRecord, usize)>> {
        let base = self.base()?;
        for record in self.card.photos.iter().rev() {
            let held = self.p.store.read_manifest(&record.manifest)?;
            if held.is_empty() {
                continue;
            }
            let pending = draft(&base, &held).len();
            return Ok((pending > 0).then(|| (record.clone(), pending)));
        }
        Ok(None)
    }

    /// Makes again a folder deleted by hand and returns the warning that says so. With unlanded work
    /// in a photo it is made at the base it had, so that `undo` of that photo brings back exactly
    /// that work (over the tip it would also take back what others landed meanwhile).
    fn recreate(&mut self) -> Result<Value> {
        self.refuse_main()?;
        let Some((photo, pending)) = self.lost_work()? else {
            self.reset_for()?;
            return Ok(json!({
                "code": "folder_recreated",
                "message": msg!(es: "la carpeta se había borrado y se creó de nuevo con la última versión; ninguna foto guarda trabajo sin entrar: lo que hubieras editado sin que jig lo fotografiara se perdió", en: "the folder had been deleted and was created again with the latest version; no snapshot holds unlanded work: whatever you had edited without jig taking a snapshot of it was lost").get(),
                "next": "jig status",
            }));
        };
        let path = self.path();
        std::fs::create_dir_all(&path)?;
        self.forget_scan();
        let base = self.base()?;
        let cfg = self.p.tip_state()?.2;
        let base_tx = TxId(self.card.base_tx);
        self.write_env_files(&cfg)?;
        self.rebase_apply(&Manifest::new(), &base, &base, base_tx)?;
        self.write_ignore(&cfg, &base)?;
        self.install_kit(&cfg, &base);
        self.save()?;
        Ok(json!({
            "code": "folder_recreated",
            "message": tr!(es: "la carpeta se había borrado y se creó de nuevo en tu base @{}; la foto {} guarda lo que no había entrado (archivos: {pending}); lo editado después de esa foto se perdió", en: "the folder had been deleted and was created again at your base @{}; snapshot {} keeps what had not landed (files: {pending}); what was edited after that snapshot was lost",
                base_tx.0, photo.id.0
            ),
            "next": tr!(es: "jig undo {} lo recupera (después jig sync trae lo nuevo del tronco)", en: "jig undo {} brings it back (then jig sync brings what is new on the trunk)", photo.id.0),
            "photo": photo.id.0,
        }))
    }

    /// `raw` (relative to the root of the folder, or absolute inside it) as a path of the project.
    pub(crate) fn inside(&self, raw: &str) -> Result<RelPath> {
        let outside = || {
            JigError::invalid(
                tr!(es: "{raw} está fuera de la carpeta {} ({}): usa rutas relativas a su raíz", en: "{raw} is outside folder {} ({}): use paths relative to its root",
                    self.card.id, self.card.path
                ),
            )
        };
        let mut rest = jig_types::slashed(raw).into_owned();
        if raw.starts_with('/') || std::path::Path::new(raw).is_absolute() {
            let asked = std::path::Path::new(raw);
            let real = jig_fs::canonicalize(self.path()).unwrap_or_else(|_| self.path());
            rest = asked
                .strip_prefix(self.path())
                .or_else(|_| asked.strip_prefix(&real))
                .ok()
                .and_then(std::path::Path::to_str)
                .map(|r| jig_types::slashed(r).into_owned())
                .ok_or_else(outside)?;
        }
        if rest.split('/').any(|c| c == "..") {
            return Err(outside());
        }
        let mut rest = rest.as_str();
        while let Some(shorter) = rest.strip_prefix("./") {
            rest = shorter;
        }
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() || rest == "." {
            return Err(JigError::invalid(
                msg!(es: "esa ruta es la carpeta entera: para descartarlo todo usa jig discard --all", en: "that path is the whole folder: to discard everything use jig discard --all").get(),
            )
            .with_next("jig discard --all"));
        }
        RelPath::new(rest)
    }

    /// Brings the named files (all of them when `named` is empty) back to the folder's base, after a
    /// safety photo. What the folder's rules or the base's rules ignore is never touched.
    fn discard(&mut self, named: &[RelPath]) -> Result<Value> {
        let photo = self.photo("discard")?;
        // With `land`s waiting, «discard» goes back to what they left.
        let base = self.draft_base()?;
        let folds = self.folds();
        // Where the disk folds names, both spellings are one file.
        let key = |p: &RelPath| match folds {
            true => name_key(p.as_str()),
            false => p.as_str().to_string(),
        };
        let covers = |named: &RelPath, path: &RelPath| {
            key(path)
                .strip_prefix(&key(named))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let mut ignored: Vec<String> = Vec::new();
        for name in named {
            let known = base
                .entries
                .keys()
                .chain(photo.manifest.entries.keys())
                .any(|p| covers(name, p));
            if known {
                continue;
            }
            if std::fs::symlink_metadata(name.to_fs_path(&self.path())).is_err() {
                return Err(JigError::not_found(tr!(es: "{name} no está en la carpeta ni en su base", en: "{name} is neither in the folder nor in its base"
                ))
                .with_details(json!({"next": msg!(es: "jig status lista lo que llevas cambiado (rutas relativas a la raíz de la carpeta)", en: "jig status lists what you have changed (paths relative to the folder root)").get()})));
            }
            ignored.push(name.as_str().to_string());
        }
        let mut rules = self.tree_rules(&base)?;
        let mut to = photo.manifest.clone();
        let mut chosen: Vec<(RelPath, &str)> = Vec::new();
        for change in diff(&base, &photo.manifest) {
            if !named.is_empty() && !named.iter().any(|n| covers(n, &change.path)) {
                continue;
            }
            let kind = match change.op {
                // New only because the draft changed the ignore rules: the base never claimed it.
                ChangeOp::Add(_) if rules.is_ignored(&change.path) => {
                    ignored.push(change.path.as_str().to_string());
                    continue;
                }
                ChangeOp::Add(_) => {
                    to.entries.remove(&change.path);
                    "new"
                }
                ChangeOp::Modify { from, .. } => {
                    to.entries.insert(change.path.clone(), from);
                    "modified"
                }
                ChangeOp::Delete(from) => {
                    to.entries.insert(change.path.clone(), from);
                    "deleted"
                }
            };
            chosen.push((change.path, kind));
        }
        to.prune_dirs();
        if let Err(e) = to.validate() {
            return Err(JigError::invalid(tr!(es: "no se puede descartar solo eso: una ruta es archivo en la base y carpeta en la tuya, o al revés ({}). Descarta también la ruta que la contiene, o jig discard --all", en: "that cannot be discarded on its own: a path is a file in the base and a folder in yours, or the other way round ({}). Discard the path that contains it too, or jig discard --all",
                e.message
            )).with_next("jig discard --all"));
        }
        self.p.store.sync_blobs()?;
        let mut out = self.apply(&photo.manifest, &to)?;
        if !out.skipped_ignored.is_empty() {
            // A rule file came back with the rest: under its rules those paths may not be ignored.
            let again = self.apply(&photo.manifest, &to)?;
            out.written.extend(again.written);
            out.deleted.extend(again.deleted);
            out.skipped_dirty = again.skipped_dirty;
            out.skipped_ignored = again.skipped_ignored;
        }
        let skipped: Vec<String> = out
            .skipped_dirty
            .iter()
            .chain(&out.skipped_ignored)
            .map(|p| p.as_str().to_string())
            .collect();
        chosen.retain(|(path, _)| !skipped.iter().any(|s| s == path.as_str()));
        self.card
            .marked
            .retain(|m| !chosen.iter().any(|(path, _)| path.as_str() == m.path));
        self.save()?;
        // `folders` and `board` read the latest photo.
        self.photo("discarded")?;
        let listed: Vec<Value> = chosen
            .iter()
            .take(LIST_CAP)
            .map(|(path, kind)| json!({"path": path.as_str(), "change": kind}))
            .collect();
        Ok(json!({
            "folder": self.card.id,
            "discarded": listed,
            "total": chosen.len(),
            "written": out.written.len(),
            "deleted": out.deleted.len(),
            "safety_photo": photo.id.0,
            "undo": (!chosen.is_empty()).then(|| format!("jig undo {}", photo.id.0)),
            "ignored": ignored,
            "skipped": skipped,
        }))
    }

    /// A change may enter the trunk while the folder is being prepared: the folder must leave `start`
    /// at the tip, not one change behind it (a clean folder has nothing to merge, so this cannot clash).
    pub(crate) fn catch_up_to_tip(&mut self) -> Result<()> {
        for _ in 0..3 {
            let (tip, tip_manifest, _) = self.p.tip_state()?;
            if tip.0 == self.card.base_tx {
                break;
            }
            let photo = self.photo("start")?;
            self.rebase_apply(&photo.manifest, &tip_manifest, &tip_manifest, tip)?;
        }
        Ok(())
    }

    /// Fills a freshly allocated folder: template clone (or trunk materialization) up to the tip.
    pub(crate) fn populate(&mut self) -> Result<()> {
        self.refuse_main()?;
        let before = jig_fs::clone_totals();
        let (tip, mut tip_manifest, cfg) = self.p.tip_state()?;
        let path = self.path();
        // The batch folder gets the tree to be checked written over it: from a trunk whose two
        // spellings this disk merges it starts with one of each, so the change that removes the
        // other can be checked. That tree is refused on the way in if it still holds both.
        if self.card.id == crate::batch::BATCH_ID {
            std::fs::create_dir_all(&path)?;
            if jig_scan::check_writable(&path, &tip_manifest).is_err() {
                tip_manifest = one_of_each(&tip_manifest).into();
            }
            // `clone_tree` wants to make it.
            let _ = std::fs::remove_dir(&path);
        }
        let template = self.p.template()?.filter(|t| t.is_dir());
        match template {
            Some(template) => {
                clone_tree(&template, &path, &cfg.template_exclude()?)?;
                self.write_env_files(&cfg)?;
                if let Some(cmd) = &cfg.commands.relocate
                    && self.p.runs_commands()
                {
                    let out = self.run(cmd, &cfg, Some(cfg.relocate_timeout()))?;
                    if !out.success() {
                        return Err(prepare_failure("relocate", &out, cfg.relocate_timeout()));
                    }
                }
                let stamps = crate::tree_cache::stamp_held(&tip_manifest, &path)?;
                self.seed_placed(&stamps);
                let photo = self.photo("start")?;
                self.rebase_apply(&photo.manifest, &tip_manifest, &tip_manifest, tip)?;
            }
            None => {
                if !self.check_out_new(&cfg, tip, &tip_manifest)? {
                    std::fs::create_dir_all(&path)?;
                    self.write_env_files(&cfg)?;
                    self.rebase_apply(&Manifest::new(), &tip_manifest, &tip_manifest, tip)?;
                }
                if let Some(cmd) = &cfg.commands.setup
                    && self.p.runs_commands()
                {
                    let out = self.run(cmd, &cfg, Some(cfg.setup_timeout()))?;
                    if !out.success() {
                        return Err(prepare_failure("setup", &out, cfg.setup_timeout()));
                    }
                }
            }
        }
        self.catch_up_to_tip()?;
        self.assign();
        self.write_ignore(&cfg, &tip_manifest)?;
        self.install_kit(&cfg, &tip_manifest);
        crate::util::crash_point("start_ready");
        // Totals are per process, so a start that runs beside another can count its files; the mode is
        // a report, not a decision.
        let made = jig_fs::clone_totals();
        let mode = jig_fs::CloneStats {
            cloned: made.cloned.saturating_sub(before.cloned),
            copied: made.copied.saturating_sub(before.copied),
        }
        .mode();
        self.card.clone_mode = (mode != "none").then(|| mode.to_string());
        self.save()
    }

    /// The tip put into a folder that is not there yet, all at once. `false` when it has to be
    /// applied file by file instead.
    fn check_out_new(&mut self, cfg: &ProjectConfig, tip: TxId, tree: &Manifest) -> Result<bool> {
        if tip.0 == 0
            || [crate::batch::BATCH_ID, crate::verify::VERIFY_ID].contains(&&*self.card.id)
        {
            return Ok(false);
        }
        // A name Windows cannot take is refused, saying which, by the write file by file.
        if cfg!(windows)
            && tree
                .entries
                .keys()
                .any(|p| jig_types::windows_name_problem(p.as_str()).is_some())
        {
            return Ok(false);
        }
        let of = self.p.store.record_head(tip)?.manifest;
        let cache = self.p.cache_dir().join("trees");
        let preserve = cfg.preserve_mtime();
        let path = self.path();
        let from = crate::tree_cache::Source {
            store: &self.p.store,
            rules: &FOLDER_RULES,
            tree,
            of,
            preserve_mtime: preserve,
        };
        let Some(stamps) = self.p.trees.check_out(&from, &cache, &path)? else {
            return Ok(false);
        };
        self.write_env_files(cfg)?;
        self.card.base = of;
        self.card.base_tx = tip.0;
        self.note_placed(&stamps, of, tree.len())?;
        Ok(true)
    }

    pub(crate) fn start_report(&self, origin: Origin) -> Result<Value> {
        let (tip, tip_manifest, cfg) = self.p.tip_state()?;
        let behind = diff(&self.base()?, &tip_manifest).len();
        Ok(json!({
            "folder": self.card.id,
            "path": self.card.path,
            "project": self.card.project,
            "task": self.card.task,
            "status": origin.name(),
            "base_tx": self.card.base_tx,
            "tip": tip.0,
            "behind": behind,
            "slot": self.card.slot,
            "port_base": cfg.port_base(self.card.slot),
            "clone_mode": self.card.clone_mode,
            "busy_zones": self.p.busy_zones(&self.card.id)?,
            "occupied_zones": self.p.occupied_zones(&self.card.id, &cfg)?,
            "approvals": self.p.approval_notices(self.card.agent.as_deref().filter(|_| self.card.agent_explicit)),
        }))
    }

    /// Brings the folder up to date with the trunk; shared by `sync` and an empty `land`.
    pub(crate) fn sync_inner(&mut self, reason: &str) -> Result<Value> {
        let snap = self.p.tip_state()?;
        self.sync_at(reason, &snap)
    }

    /// Like `sync_inner`, against the trunk photo `snap` (read once by the caller, who uses the same
    /// photo to mark the conflicts this returns).
    pub(crate) fn sync_at(&mut self, reason: &str, snap: &TipState) -> Result<Value> {
        self.require_busy()?;
        self.refuse_sync_with_queue()?;
        let (tip, tip_manifest) = (snap.0, &snap.1);
        // What the folder landed without being brought to the tip is not in an older copy: joining
        // with that one would take it out of the folder.
        if self.card.landed_tx > tip.0 {
            return Err(JigError::new(
                ErrorCode::Unavailable,
                tr!(es: "esta máquina aún no tiene el @{} del tronco, con lo que entraste: repite cuando el servidor responda", en: "this machine does not have the trunk's @{} yet, with what you landed: try again once the server answers", self.card.landed_tx),
            ));
        }
        let photo = self.photo(reason)?;
        let base = self.base()?;
        self.check_respelling(&base, tip_manifest)?;
        let cfg = &draft_config(&self.p.store, &base, &photo.manifest, tip_manifest, &snap.2)?;
        let kit = MergeKit::new(&self.p.store, cfg)?
            .by_hand(!self.p.runs_commands())
            .following(self.p);
        // Files with conflict marks are planned as the folder's own lines; what the agent already
        // edited by hand waits for `jig resolve` untouched.
        let seen = self.plan_photo(&photo.manifest, tip_manifest)?;
        // Where a respelled directory is one directory on disk, what the folder holds in it is
        // merged under the trunk's spelling.
        let folds = self.folds();
        let held = |m: &Manifest| match folds {
            true => jig_core::respell(m, &base, tip_manifest),
            false => m.clone(),
        };
        let mut plan = sync_plan(
            &held(&base),
            &held(&seen.manifest),
            tip_manifest,
            &kit.merger(),
        );
        plan.incoming = jig_core::diff(&photo.manifest, &plan.to_apply_to);
        plan.to_apply_from = photo.manifest.clone();
        // Asked before the folder is touched: a refused regeneration must still be there to run.
        if !plan.regenerate.is_empty() && self.p.runs_commands() {
            self.p.require_trust(cfg)?;
        }
        for c in &plan.conflicts {
            let held = seen.held.contains(&c.path);
            if let Some(entry) = photo.manifest.get(&c.path).filter(|_| held) {
                plan.to_apply_to.entries.insert(c.path.clone(), *entry);
            }
        }
        let before = self.card.base_tx;
        let landed_tx = if plan.conflicts.is_empty() {
            tip
        } else {
            TxId(before)
        };
        // The base is the tip already and the join leaves the folder and the base as they are:
        // writing it would end with the same card, after storing and applying whole trees. With the
        // base behind, even a write of nothing is made: it moves what the card records.
        let idle = before == tip.0
            && plan.conflicts.is_empty()
            && plan.to_apply_from == plan.to_apply_to
            && plan.new_base == base;
        let out = if idle {
            // What a write does to the folder besides the trees.
            self.make_way_for_trunk(&plan.to_apply_to)?;
            ApplyOutcome::default()
        } else {
            self.rebase_apply(
                &plan.to_apply_from,
                &plan.to_apply_to,
                &plan.new_base,
                landed_tx,
            )?
        };
        let mut regenerated: Vec<String> = Vec::new();
        if !plan.regenerate.is_empty() {
            let done = self.regenerate(cfg, &plan.regenerate)?;
            regenerated.extend(done.iter().map(|(p, _)| p.as_str().to_string()));
            self.photo("regenerate")?;
        }
        let new_base = self.p.store.manifest_shared(&self.card.base)?;
        let my_draft: Vec<String> = diff(&new_base, &plan.to_apply_to)
            .iter()
            .map(|c| c.path.as_str().to_string())
            .collect();
        let skipped: Vec<&str> = out
            .skipped_dirty
            .iter()
            .chain(&out.skipped_ignored)
            .map(RelPath::as_str)
            .collect();
        // Where the two spellings are two files, deleting yours does not stop the trunk's new one.
        let came_back = match folds {
            true => Vec::new(),
            false => came_back(&base, &seen.manifest, tip_manifest),
        };
        let blocked = self.blocked_paths(&out.skipped_dirty, &plan.to_apply_to);
        let notices: Vec<String> = (!blocked.is_empty())
            .then(|| crate::main_folder::blocked_notice(&blocked))
            .into_iter()
            .collect();
        Ok(json!({
            "folder": self.card.id,
            "blocked": blocked,
            "notices": notices,
            "came_back": came_back,
            "tip": tip.0,
            "base_tx_before": before,
            "base_tx": self.card.base_tx,
            "photo": photo.id.0,
            "manifest": photo.hash,
            "entered": change_summary(&plan.incoming, LIST_CAP),
            "conflicts": self.p.conflict_list(before, &plan.conflicts),
            "joined": joined_list(&plan.joined),
            "renumbered": renumbered_list(&plan.renumbered),
            "regenerated": regenerated,
            "draft": my_draft.len(),
            "overlaps": self.p.overlap_notices(&self.card.id, cfg, &my_draft)?,
            "skipped": skipped,
            "ignored_tracked": out.ignored_tracked.iter().map(RelPath::as_str).collect::<Vec<_>>(),
            "commands": {"test": cfg.commands.test, "check": cfg.commands.check, "agent_test": cfg.commands.agent_test, "test_timeout_s": cfg.test_timeout_s(), "trust": self.p.trust_state(cfg)?.unwrap_or_else(|| json!({"trusted": true})), "agents_test": cfg.verify.agents_test()},
        }))
    }
}

/// The files the folder had deleted that the trunk now has under another spelling, so they are
/// there again.
fn came_back(base: &Manifest, seen: &Manifest, tip: &Manifest) -> Vec<Value> {
    let added: std::collections::HashMap<String, &RelPath> = tip
        .entries
        .keys()
        .filter(|p| !base.entries.contains_key(*p))
        .map(|p| (jig_types::name_key(p.as_str()), p))
        .collect();
    base.entries
        .iter()
        .filter(|(p, e)| {
            e.kind != jig_types::EntryKind::Dir
                && !seen.entries.contains_key(*p)
                && !tip.entries.contains_key(*p)
        })
        .filter_map(|(p, _)| {
            let new = added.get(&jig_types::name_key(p.as_str()))?;
            Some(json!({"deleted": p.as_str(), "path": new.as_str()}))
        })
        .take(LIST_CAP)
        .collect()
}

impl Project {
    /// Paths other busy folders are changing, according to their latest photo.
    pub(crate) fn busy_zones(&self, except: &str) -> Result<Value> {
        let mut zones = Vec::new();
        for card in self.list_cards()? {
            if card.id == except || card.state != FolderState::Busy {
                continue;
            }
            let paths = self.card_draft(&card)?;
            if paths.is_empty() {
                continue;
            }
            let listed: Vec<&str> = paths
                .iter()
                .map(|c| c.path.as_str())
                .take(LIST_CAP)
                .collect();
            zones.push(json!({
                "folder": card.id,
                "task": card.task,
                "total": paths.len(),
                "paths": listed,
            }));
        }
        Ok(Value::Array(zones))
    }

    /// The draft of a folder according to its latest photo (without scanning it).
    pub(crate) fn card_draft(&self, card: &FolderCard) -> Result<Vec<jig_types::Change>> {
        let Some(last) = card.photos.last() else {
            return Ok(Vec::new());
        };
        let key = (card.base, last.manifest);
        if let Some(known) = lock(&self.drafts).get(&key) {
            return Ok(known.to_vec());
        }
        let base = self.store.manifest_shared(&card.base)?;
        let photo = self.store.read_manifest(&last.manifest)?;
        // A scratch notes file (`nota.md`) is not work another agent could clash with: two agents
        // that both keep one at the root must not be told they are changing the same file.
        let changes: Vec<_> = draft(&base, &photo)
            .into_iter()
            .filter(|c| !is_scratch_notes(c.path.as_str()))
            .collect();
        let mut drafts = lock(&self.drafts);
        // Entries of photos no card holds any more are never asked for again: start over.
        if drafts.len() >= DRAFTS_KEPT {
            drafts.clear();
        }
        drafts.insert(key, Arc::new(changes.clone()));
        Ok(changes)
    }

    /// `start(project, task, agent)`: the folder of this task, a free one reset to the tip, or a new one.
    ///
    /// The allocation lock is held only to choose and reserve the folder (a card in state `assigning`
    /// or `creating`); scanning, applying, cloning and running `relocate` happen outside it, so
    /// starts of different folders run in parallel. A busy folder is returned again only when the
    /// caller named its agent (`explicit`) and both task and agent match: without an agent id two
    /// agents with the same task text would otherwise end up in one folder.
    pub fn start(&self, task: &str, agent: Option<&str>, model: Option<&str>) -> Result<Value> {
        self.start_as(task, agent, model, None, None)
    }

    /// A new agent name is `[A-Za-z0-9._-]`, 1 to 64 of them; `/` joins the names of an agent and its
    /// sub-agent. A name a folder already carries stays.
    fn check_new_agent(&self, name: &str) -> Result<()> {
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        let part = |p: &str| (1..=AGENT_PART_MAX).contains(&p.len()) && p.chars().all(allowed);
        if (name.len() <= AGENT_PATH_MAX && name.split('/').all(part))
            || self
                .list_cards()?
                .iter()
                .any(|c| c.agent.as_deref() == Some(name))
        {
            return Ok(());
        }
        let mut proposed: String = name
            .nfkd()
            .filter(|&c| !is_combining_mark(c))
            .map(|c| if allowed(c) || c == '/' { c } else { '-' })
            .take(AGENT_PART_MAX)
            .collect();
        if proposed.is_empty() {
            proposed = "agente".into();
        }
        Err(JigError::invalid(
            tr!(es: "nombre de agente no válido: {name:?} (solo letras sin acento, números, «.», «_» y «-», hasta 64). Usa por ejemplo {proposed}", en: "invalid agent name: {name:?} (only unaccented letters, digits, “.”, “_” and “-”, up to 64). Use for example {proposed}"
            ),
        ))
    }

    /// Like [`Project::start`], also declaring the person behind the agent (`human`). Both `model`
    /// and `human` are what the caller says (P4.8): they go to the card and to the record of every
    /// change the folder lands.
    pub fn start_as(
        &self,
        task: &str,
        agent: Option<&str>,
        model: Option<&str>,
        human: Option<&str>,
        responsible: Option<&jig_types::Responsible>,
    ) -> Result<Value> {
        self.start_marked(task, agent, model, human, responsible, false)
    }

    /// [`Project::start_as`]; with `for_request` the folder is one the server takes for its own work.
    pub(crate) fn start_marked(
        &self,
        task: &str,
        agent: Option<&str>,
        model: Option<&str>,
        human: Option<&str>,
        responsible: Option<&jig_types::Responsible>,
        for_request: bool,
    ) -> Result<Value> {
        self.ensure_open()?;
        // Before anything is made. The server's own work on what exists goes on.
        if let Some(mount) = jig_fs::windows_mount(&self.work_default).filter(|_| !for_request) {
            return Err(JigError::invalid(jig_fs::windows_mount_refusal(
                &self.work_default,
                &mount,
            )));
        }
        let identity = agent.map(str::trim).filter(|a| !a.is_empty());
        if let Some(name) = identity {
            self.check_new_agent(name)?;
        }
        let others = identity.map_or_else(Vec::new, |a| self.other_busy_of(a, task.trim()));
        let same_task_exists = identity.is_some_and(|a| {
            self.list_cards().unwrap_or_default().iter().any(|c| {
                c.state != FolderState::Free
                    && c.agent_explicit
                    && c.agent.as_deref() == Some(a)
                    && c.task.as_deref() == Some(task.trim())
            })
        });
        let policy = self
            .tip_config()
            .map(|c| c.start.policy().to_string())
            .unwrap_or_else(|_| "warn".into());
        if !others.is_empty() && !same_task_exists && policy == "refuse" {
            let first = others[0]["folder"].as_str().unwrap_or("");
            return Err(JigError::invalid(tr!(es: "ya tienes la carpeta {first} ocupada con otra tarea: entra o suelta ese trabajo (jig land / jig release) antes de empezar «{}»", en: "you already have folder {first} busy with another task: land or release that work (jig land / jig release) before starting “{}”",
                task.trim()
            ))
            .with_details(json!({"reason": "identity_busy", "other_busy_folders": others, "next": msg!(es: "jig land \"por qué\" o jig release en esa carpeta", en: "jig land \"why\" or jig release in that folder").get()})));
        }
        let mut started = self.start_core(task, agent, model, human, responsible, for_request)?;
        if !others.is_empty() && started["status"] != "existing" && policy != "off" {
            started["other_busy_folders"] = Value::Array(others.clone());
            started["warnings"] = json!([{
                "code": "identity_busy",
                "message": msg!(es: "esta identidad ya tiene otra carpeta ocupada con otra tarea; no se mezclan: cada tarea tiene su carpeta", en: "this identity already has another folder busy with another task; they do not mix: each task has its own folder").get(),
                "next": msg!(es: "entra o suelta el trabajo de la otra carpeta cuando termines", en: "land or release the work in the other folder when you are done").get(),
            }]);
        }
        if started["status"] != "existing" {
            self.emit(
                "folder_started",
                json!({
                    "folder": started["folder"],
                    "agent": agent,
                    "model": model,
                    "responsible": responsible.map(|r| &r.id),
                    "task": started["task"],
                    "base_tx": started["base_tx"],
                }),
            );
        }
        Ok(started)
    }

    /// Puts the responsible of the folder a `start` got into its report, with the warning a project
    /// that requires one gives when there is none.
    pub(crate) fn note_responsible(&self, started: &mut Value) -> Result<()> {
        let Some(folder) = started["folder"].as_str().map(str::to_string) else {
            return Ok(());
        };
        let current = self.with_folder(&folder, |ctx| Ok(ctx.card.responsible.clone()))?;
        started["responsible"] = json!(current);
        if current.is_none() && self.tip_config()?.project.require_responsible {
            let mut warnings = started["warnings"].as_array().cloned().unwrap_or_default();
            warnings.push(json!({
                "code": "responsible_required",
                "message": msg!(es: "este proyecto exige un responsable del agente y no declaraste ninguno: jig land fallará con Forbidden", en: "this project requires someone responsible for the agent and you declared none: jig land will fail with Forbidden").get(),
                "next": msg!(es: "exporta JIG_RESPONSIBLE=<id> (o pasa --responsible <id>) y repite jig start", en: "export JIG_RESPONSIBLE=<id> (or pass --responsible <id>) and run jig start again").get(),
            }));
            started["warnings"] = Value::Array(warnings);
        }
        Ok(())
    }

    pub(crate) fn start_core(
        &self,
        task: &str,
        agent: Option<&str>,
        model: Option<&str>,
        human: Option<&str>,
        responsible: Option<&jig_types::Responsible>,
        for_request: bool,
    ) -> Result<Value> {
        let task = task.trim();
        if task.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "la tarea no puede estar vacía", en: "the task cannot be empty").get(),
            ));
        }
        let explicit = agent.map(str::trim).filter(|a| !a.is_empty());
        let who = Assignee {
            task,
            agent: explicit.unwrap_or("agent"),
            explicit: explicit.is_some(),
            model: model.map(str::trim).filter(|m| !m.is_empty()),
            human: human.map(str::trim).filter(|h| !h.is_empty()),
            responsible,
            for_request,
        };
        for _ in 0..START_ATTEMPTS {
            match self.reserve(&who)? {
                Reserved::Existing(id) => {
                    match self.with_folder(&id, |ctx| {
                        // A folder deleted by hand is made again, not reported as if it were there.
                        let gone = ctx.is_for(&who) && !ctx.path().is_dir();
                        let recreated = match gone {
                            true => Some(ctx.recreate()?),
                            false => None,
                        };
                        let mut report = ctx.existing_report(&who)?;
                        if let Some(warning) = recreated
                            && let Some(report) = report.as_mut()
                        {
                            if !report["warnings"].is_array() {
                                report["warnings"] = json!([]);
                            }
                            if let Some(warnings) = report["warnings"].as_array_mut() {
                                warnings.push(warning);
                            }
                        }
                        if report.is_some() {
                            ctx.declare(who.model, who.human)?;
                            ctx.declare_responsible(who.responsible.cloned())?;
                        }
                        Ok(report)
                    }) {
                        Ok(Some(report)) => return Ok(report),
                        Ok(None) => {}
                        Err(e) if e.code == ErrorCode::NotFound => {}
                        Err(e) => return Err(e),
                    }
                }
                Reserved::Reused(id) => {
                    let started = self.with_folder(&id, |ctx| {
                        ctx.reset_for()?;
                        ctx.start_report(Origin::Reused)
                    });
                    if started.is_err() {
                        let _ = self.with_folder(&id, |ctx| {
                            if ctx.card.state == FolderState::Assigning {
                                ctx.card.free();
                                ctx.save()?;
                            }
                            Ok(())
                        });
                    }
                    return started;
                }
                Reserved::Created(id, path) => {
                    let created = self.with_folder(&id, |ctx| {
                        ctx.populate()?;
                        ctx.start_report(Origin::Created)
                    });
                    if created.is_err() {
                        let _ = std::fs::remove_dir_all(&path);
                        let _ = std::fs::remove_file(self.cards_dir().join(format!("{id}.json")));
                    }
                    return created;
                }
            }
        }
        Err(
            busy(msg!(es: "no se pudo reservar una carpeta para la tarea; vuelve a intentar jig start", en: "no folder could be reserved for the task; try jig start again").get())
                .with_next(msg!(es: "jig start \"tarea\"", en: "jig start \"task\"").get()),
        )
    }

    /// Chooses the folder for a `start` and records the choice in its card, under the allocation lock.
    pub(crate) fn reserve(&self, who: &Assignee<'_>) -> Result<Reserved> {
        let _family = lock(&self.family.alloc);
        let _alloc = lock(&self.alloc);
        if self.is_retired() {
            return Err(JigError::not_found(
                tr!(es: "el proyecto {} no existe", en: "project {} does not exist",
                    self.name
                ),
            ));
        }
        let cards = self.list_cards()?;
        if who.explicit
            && let Some(card) = cards.iter().find(|c| {
                c.state != FolderState::Free
                    && c.agent_explicit
                    && c.task.as_deref() == Some(who.task)
                    && c.agent.as_deref() == Some(who.agent)
            })
        {
            return Ok(Reserved::Existing(card.id.clone()));
        }
        for card in cards.iter().filter(|c| c.state == FolderState::Free) {
            // A folder another operation holds is skipped: the lock is never waited for here.
            let reserved = self.try_with_folder(&card.id, |ctx| {
                if ctx.card.state != FolderState::Free {
                    return Ok(false);
                }
                ctx.card.state = FolderState::Assigning;
                who.write_to(&mut ctx.card);
                ctx.save()?;
                Ok(true)
            });
            match reserved {
                Some(Ok(true)) => return Ok(Reserved::Reused(card.id.clone())),
                Some(Err(e)) => return Err(e),
                Some(Ok(false)) | None => {}
            }
        }
        // Slots are numbered across the trunks of the project: the ports of a folder come from its slot.
        let sibling_max = self
            .family
            .names()
            .into_iter()
            .filter(|n| n != self.trunk())
            .filter_map(|n| self.family.get(&n))
            .flat_map(|p| p.list_cards().unwrap_or_default())
            .map(|c| c.slot)
            .max()
            .unwrap_or(0);
        let slot = cards
            .iter()
            .map(|c| c.slot)
            .max()
            .unwrap_or(0)
            .max(sibling_max)
            + 1;
        if slot > MAX_FOLDERS {
            return Err(busy(
                tr!(es: "el proyecto ya tiene {MAX_FOLDERS} carpetas y todas están ocupadas", en: "the project already has {MAX_FOLDERS} folders and all of them are busy"
                ),
            ));
        }
        let id = format!("{}-{slot:02}", self.name);
        let path = self.work_default.join(&self.name).join(&id);
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} ya existe y no es una carpeta de jig", en: "{} already exists and is not a jig folder", path.display()),
            )
            .server_path(&path));
        }
        let mut card = FolderCard {
            id: id.clone(),
            project: self.base_name().to_string(),
            path: path.to_string_lossy().into_owned(),
            state: FolderState::Creating,
            task: None,
            agent: None,
            model: None,
            human: None,
            responsible: None,
            graft: None,
            agent_explicit: false,
            base: self.store.put_manifest(&Manifest::new())?,
            base_tx: 0,
            slot,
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
        who.write_to(&mut card);
        self.store.sync_blobs()?;
        card.save(&self.cards_dir())?;
        Ok(Reserved::Created(id, path))
    }

    /// `photo(folder, reason)`: records the folder's current state.
    pub fn photo(&self, folder: &str, caller: Option<&str>, reason: &str) -> Result<Value> {
        let trial = jig_store::Trial::new(false);
        let taken = trial.run(|| {
            self.with_folder(folder, |ctx| {
                ctx.check_owner(caller)?;
                let photo = ctx.photo(reason)?;
                self.store.sync_blobs()?;
                let draft = draft(&ctx.base()?, &photo.manifest);
                Ok(json!({
                    "folder": ctx.card.id,
                    "photo": photo.id.0,
                    "manifest": photo.hash,
                    "files": photo.manifest.len(),
                    "new_blobs": photo.new_blobs,
                    "draft": change_summary(&draft, LIST_CAP),
                }))
            })
        });
        // A photo refused for room keeps nothing of what fitted before the file that did not.
        if matches!(&taken, Err(e) if e.code == jig_types::ErrorCode::QuotaExceeded) {
            self.forget_refused(folder, trial.stored(), false);
        }
        taken
    }

    /// `sync(folder)`: brings the folder up to date with the trunk.
    pub fn sync(&self, folder: &str, caller: Option<&str>, resolve: bool) -> Result<Value> {
        self.ensure_open()?;
        self.even_when_full(folder, |ctx| {
            ctx.check_owner(caller)?;
            // One photo of the trunk for the join, the conflict list and the marks: a change that
            // lands meanwhile shows up in the next `sync`, never half in this one.
            let (mut result, snap) = if resolve {
                ctx.require_busy()?;
                ctx.sync_with_resolver()?
            } else {
                let snap = self.tip_state()?;
                (ctx.sync_at("sync", &snap)?, snap)
            };
            #[cfg(test)]
            tests::between_sync_and_marks(self);
            ctx.mark_conflicts(&mut result, &snap)?;
            Ok(result)
        })
    }

    /// `resolve(folder, path, take)`: closes one file conflict.
    ///
    /// Idempotent by request id like `land`: the response is stored before the folder is touched, and
    /// a retry (the server died between the write and the answer) is answered from the store as long
    /// as the folder's base for the path is still the trunk entry the resolution recorded.
    pub fn resolve(
        &self,
        request_id: &str,
        folder: &str,
        caller: Option<&str>,
        path: &str,
        take: &str,
    ) -> Result<Value> {
        // `edited`: the agent fixed the marked stretches by hand and closes the path as the file stands.
        let take_name = take;
        let (take, edited) = match take {
            "mine" => (Take::Mine, false),
            "theirs" => (Take::Theirs, false),
            "edited" => (Take::Mine, true),
            other => {
                return Err(JigError::invalid(
                    tr!(es: "take debe ser 'mine', 'theirs' o 'edited', no '{other}'", en: "take must be 'mine', 'theirs' or 'edited', not '{other}'"
                    ),
                ));
            }
        };
        let path = RelPath::new(path)?;
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            if let Some(replayed) = ctx.replay_resolve(request_id, &path, take_name)? {
                return Ok(replayed);
            }
            ctx.require_busy()?;
            let photo = ctx.photo("resolve")?;
            let base = ctx.base()?;
            let (tip, tip_manifest, cfg) = self.tip_state()?;
            let cfg = draft_config(&self.store, &base, &photo.manifest, &tip_manifest, &cfg)?;
            let kit = MergeKit::new(&self.store, &cfg)?
                .by_hand(!self.runs_commands())
                .following(self);
            // Resolved by hand and the trunk moved since: take in what does not touch the resolution.
            let followed = if edited {
                ctx.follow_trunk(&path, &photo.manifest, &base, &tip_manifest, &cfg)?
            } else {
                None
            };
            let mut current = photo.manifest.clone();
            if let Some(entry) = followed {
                current.entries.insert(path.clone(), entry);
            }
            let seen = ctx.plan_photo(&current, &tip_manifest)?;
            let merged = merge_files(&base, &seen.manifest, &tip_manifest, &kit.merger());
            let was_marked = ctx.card.marked.iter().any(|m| m.path == path.as_str());
            let open = merged.conflicts.iter().find(|c| c.path == path);
            if open.is_none() && !was_marked {
                return Err(JigError::invalid(tr!(es: "{path} no tiene un conflicto abierto en la carpeta {}", en: "{path} has no open conflict in folder {}",
                    ctx.card.id
                )));
            }
            if edited && !was_marked {
                return Err(JigError::invalid(tr!(es: "{path} no tiene marcas de choque: elige jig resolve {path} --theirs (te quedas con el tronco) o --mine (con lo tuyo)", en: "{path} has no clash markers: choose jig resolve {path} --theirs (you keep the trunk’s) or --mine (yours)"
                ))
                .with_details(json!({"reason": "not_marked", "path": path.as_str()})).with_next(format!("jig resolve {path} --theirs")));
            }
            if edited && seen.stale.contains(&path) && followed.is_none() {
                return Err(JigError::invalid(tr!(es: "el tronco volvió a cambiar en {path}, después de marcarlo, lo que resolviste: jig sync lo marca de nuevo contra lo último (tu edición queda dentro de las marcas)", en: "the trunk changed what you resolved in {path} again, after marking it: jig sync marks it again against the latest (your edit stays inside the markers)"
                ))
                .with_details(json!({"reason": "stale_marks", "path": path.as_str()})).with_next("jig sync"));
            }
            if edited && seen.marked.contains(&path) {
                return Err(JigError::invalid(tr!(es: "{path} todavía tiene marcas de choque (líneas <<<<<<< mine, ||||||| base, =======, >>>>>>> theirs): edita cada tramo, deja solo el código final sin ninguna de esas líneas y repite jig resolve {path}", en: "{path} still has clash markers (lines <<<<<<< mine, ||||||| base, =======, >>>>>>> theirs): edit each section, leave only the final code with none of those lines and run jig resolve {path} again"
                ))
                .with_details(json!({"reason": "marks_left", "path": path.as_str()})).with_next(format!("jig resolve {path}")));
            }
            // What the choice throws away, counted before anything is written.
            let content = |e: Option<&jig_types::Entry>| e.and_then(|e| self.store.read(&e.hash).ok());
            // A file the trunk renamed is resolved at its new name: the folder moves it there.
            let (mut base, mut current) = (base, current);
            if let Some(moved) = merged
                .moved
                .iter()
                .find(|m| m.folder_moves && m.to == path)
            {
                for tree in [&mut base, &mut current] {
                    if let Some(entry) = tree.entries.remove(&moved.from) {
                        tree.entries.insert(moved.to.clone(), entry);
                        tree.prune_dirs();
                    }
                }
            }
            let renamed = open.and_then(|c| c.rename.as_ref());
            let discarded = {
                let (b, m, t) = (
                    content(base.get(&path)).unwrap_or_default(),
                    content(seen.manifest.get(&path)),
                    content(tip_manifest.get(&path)),
                );
                let side = match (take, edited) {
                    (_, true) => None,
                    (Take::Theirs, _) => Some("mine"),
                    (Take::Mine, _) => Some("theirs"),
                };
                let from = if side == Some("mine") { m.clone() } else { t.clone() };
                let against = if side == Some("mine") { t } else { m };
                let counted = from
                    .zip(against)
                    .and_then(|(f, o)| crate::conflict_marks::lost(&b, &f, &o));
                match (side, counted) {
                    (Some(side), Some(d)) => json!({"side": side, "hunks": d.hunks, "added": d.added, "removed": d.removed}),
                    (Some(side), None) => json!({"side": side, "hunks": null}),
                    _ => Value::Null,
                }
            };
            // A conflict about names closes every path it holds at once.
            let (resolution, renamed_tree) = match renamed {
                Some(rename) if !edited => {
                    let (new_base, after) = jig_core::resolve_rename(
                        &base,
                        &current,
                        &tip_manifest,
                        &path,
                        rename,
                        take == Take::Theirs,
                        &kit.merger(),
                    );
                    after.validate()?;
                    let resolution = jig_core::Resolution {
                        path: path.clone(),
                        new_base,
                        folder: FolderAction::Keep,
                    };
                    (resolution, Some(after))
                }
                _ => (resolve(&base, &tip_manifest, &path, take), None),
            };
            if let Err(e) = resolution.new_base.validate() {
                // The trunk made a file a directory (or the reverse) and the other paths of that
                // clash are still conflicts: closing this one first would give an impossible base.
                let other = e
                    .details
                    .get("file")
                    .and_then(Value::as_str)
                    .zip(e.details.get("child").and_then(Value::as_str))
                    .map(|(file, child)| if path.as_str() == file { child } else { file })
                    .unwrap_or(msg!(es: "el otro archivo", en: "the other file").get())
                    .to_string();
                return Err(JigError::invalid(tr!(es: "{path} no se puede resolver todavía: choca como archivo y directorio con {other}; resuelve primero {other}", en: "{path} cannot be resolved yet: it clashes as file and directory with {other}; resolve {other} first"
                ))
                .with_details(json!({"reason": "resolve_order", "path": path.as_str(), "first": other})));
            }
            let mut after = renamed_tree.unwrap_or_else(|| current.clone());
            match resolution.folder {
                FolderAction::Keep => {
                    // `--mine` over a file that still has marks: back to the folder's own lines.
                    if !edited
                        && seen.marked.contains(&path)
                        && let Some(entry) = seen.manifest.get(&path)
                    {
                        after.entries.insert(path.clone(), *entry);
                    }
                }
                FolderAction::Write(entry) => {
                    after.entries.insert(path.clone(), entry);
                }
                FolderAction::Remove => {
                    after.entries.remove(&path);
                }
            }
            ctx.card.marked.retain(|m| m.path != path.as_str());
            let remaining =
                merge_files(&resolution.new_base, &after, &tip_manifest, &kit.merger());
            let response = json!({
                "folder": ctx.card.id,
                "path": path.as_str(),
                "take": take_name,
                "discarded": discarded,
                "tip": tip.0,
                "conflicts": self.conflict_list(ctx.card.base_tx, &remaining.conflicts),
            });
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: "resolve".into(),
                    response: response.clone(),
                    check: Some(json!({"path": path.as_str(), "entry": tip_manifest.get(&path)})),
                },
                true,
            )?;
            let base_tx = TxId(ctx.card.base_tx);
            let out = ctx.rebase_apply(&photo.manifest, &after, &resolution.new_base, base_tx)?;
            if !out.skipped_dirty.is_empty() || !out.skipped_ignored.is_empty() {
                ledger::forget(&self.home, request_id);
                return Err(JigError::new(
                    ErrorCode::Busy,
                    tr!(es: "no se pudo escribir {path} en la carpeta; vuelve a intentarlo", en: "{path} could not be written to the folder; try again"),
                ));
            }
            Ok(response)
        })
    }

    /// `diff(folder, path)`: the folder's draft against its base, as unified diffs.
    pub fn diff_draft(
        &self,
        folder: &str,
        caller: Option<&str>,
        only: Option<&str>,
        opts: crate::diffs::DiffOpts,
        snapshot: Option<&str>,
    ) -> Result<Value> {
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            ctx.diff_draft(only, opts, snapshot)
        })
    }

    /// `undo(folder, photo)`: safety photo, then back to the requested photo.
    pub fn undo(&self, folder: &str, caller: Option<&str>, photo_id: u64) -> Result<Value> {
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            let target = ctx
                .card
                .photos
                .iter()
                .find(|p| p.id == PhotoId(photo_id))
                .cloned()
                .ok_or_else(|| {
                    JigError::not_found(tr!(es: "la carpeta {} no tiene la foto {photo_id}", en: "folder {} has no snapshot {photo_id}",
                        ctx.card.id
                    ))
                    .with_details(json!({"next": msg!(es: "jig photos lista las fotos de tu carpeta y jig undo <foto> vuelve a una", en: "jig photos lists your folder’s snapshots and jig undo <snapshot> goes back to one").get()}))
                })?;
            let wanted = self.store.read_manifest(&target.manifest)?;
            let safety = ctx.photo("undo")?;
            self.store.sync_blobs()?;
            let out = ctx.apply(&safety.manifest, &wanted)?;
            ctx.forget_marks_undone(&out.written, &wanted);
            ctx.save()?;
            crate::main_folder::moved(&self.follow_hook);
            let skipped: Vec<&str> = out
                .skipped_dirty
                .iter()
                .chain(&out.skipped_ignored)
                .map(RelPath::as_str)
                .collect();
            Ok(json!({
                "folder": ctx.card.id,
                "restored": photo_id,
                "safety_photo": safety.id.0,
                "written": out.written.len(),
                "deleted": out.deleted.len(),
                "skipped": skipped,
            }))
        })
    }

    /// `discard(folder, paths | all)`: files of the folder back to its base (not to the tip), with a
    /// safety photo that `undo` takes back.
    pub fn discard(
        &self,
        folder: &str,
        caller: Option<&str>,
        paths: &[String],
        all: bool,
    ) -> Result<Value> {
        if all != paths.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "di qué descartar: jig discard <ruta>... o jig discard --all (una de las dos)", en: "say what to discard: jig discard <path>... or jig discard --all (one of the two)").get(),
            )
            .with_next("jig discard --all"));
        }
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            ctx.require_busy()?;
            // Every path is checked before anything is written.
            let named = paths
                .iter()
                .map(|p| ctx.inside(p))
                .collect::<Result<Vec<_>>>()?;
            let done = ctx.discard(&named)?;
            crate::main_folder::moved(&self.follow_hook);
            Ok(done)
        })
    }

    /// `cat(folder, path)`: a file as the folder's base holds it.
    pub fn cat_base(&self, folder: &str, caller: Option<&str>, path: &str) -> Result<Value> {
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            let path = ctx.inside(path)?;
            let base = ctx.draft_base()?;
            let entry = base.get(&path).ok_or_else(|| {
                JigError::not_found(tr!(es: "{path} no está en la base de la carpeta (@{}): es nuevo, está ignorado o la ruta no es esa", en: "{path} is not in the folder’s base (@{}): it is new, it is ignored or that is not the path",
                    ctx.card.base_tx
                ))
                .with_details(json!({"next": msg!(es: "jig status lista lo que llevas cambiado; jig tree lista los archivos del tronco", en: "jig status lists what you have changed; jig tree lists the trunk’s files").get()}))
            })?;
            self.entry_report(ctx.card.base_tx, &path, entry)
        })
    }

    /// `release(folder)`: photo, then the folder becomes free.
    ///
    /// A release by an agent that no longer holds the folder (its first answer was lost, the folder
    /// was released and given to another agent, and the request came again) changes nothing and
    /// answers that the caller's hold is over.
    pub fn release(&self, folder: &str, caller: Option<&str>) -> Result<Value> {
        self.release_as(folder, caller, false, false, true)
    }

    /// `release` of a folder whose draft is not wanted any more: its photo stays in the card.
    /// For the server's own folders and those of sub-agents: whatever the folder still waits for
    /// goes with it.
    pub(crate) fn release_discarding(&self, folder: &str, caller: Option<&str>) -> Result<Value> {
        self.release_as(folder, caller, false, true, false)
    }

    /// The `release` operation: `discard` says the draft is not wanted.
    pub(crate) fn release_with(
        &self,
        folder: &str,
        caller: Option<&str>,
        discard: bool,
    ) -> Result<Value> {
        self.release_as(folder, caller, false, discard, true)
    }

    /// `release` of a folder the server took for a request's own files (`land` with files, git
    /// push): nothing in it is anybody's work, so nothing keeps it busy.
    pub(crate) fn release_scratch(&self, folder: &str, caller: Option<&str>) -> Result<Value> {
        self.release_as(folder, caller, true, true, false)
    }

    fn release_as(
        &self,
        folder: &str,
        caller: Option<&str>,
        scratch: bool,
        discard: bool,
        keeps_pending: bool,
    ) -> Result<Value> {
        let trial = jig_store::Trial::new(false);
        let mut unsaved = false;
        if FolderCard::load(&self.cards_dir(), folder).is_ok_and(|c| c.main) {
            return Err(crate::main_folder::not_released());
        }
        // What could not be kept or had to be deleted for lack of room, said to who released.
        let mut deleted = false;
        let released = trial.run(|| self.with_folder_letting_go(folder, scratch, |ctx| {
            if ctx.check_owner(caller).is_err() {
                return Ok(json!({"folder": ctx.card.id, "released": true, "already": true}));
            }
            // Letting go of a folder never needs its draft to be stored.
            let mut full = false;
            let photo = match ctx.photo("release") {
                Ok(photo) => Some(photo),
                Err(e) if no_room(&e) => {
                    full = true;
                    // Stored if it fits, and then the card keeps it: written once there is room.
                    ctx.scan().ok().map(|mut photo| {
                        photo.id = ctx.card.add_photo(photo.hash, "release");
                        photo
                    })
                }
                // Deleted already, by a release that could not write the card.
                Err(_) if discard && !ctx.path().exists() => None,
                Err(e) if refused_for_room(&e) => {
                    unsaved = true;
                    None
                }
                Err(e) if scratch => {
                    ctx.stuck = Some((ctx.card.base_tx, e));
                    None
                }
                Err(e) => return Err(e),
            };
            self.store.sync_blobs()?;
            let pending = match &photo {
                Some(photo) => draft(&ctx.base()?, &photo.manifest),
                None if full => draft(&ctx.base()?, &ctx.look()?),
                None => Vec::new(),
            };
            // A scratch notes file is not work: it does not keep a folder busy.
            let held: Vec<_> = pending
                .iter()
                .filter(|c| !is_scratch_notes(c.path.as_str()))
                .collect();
            // Letting go would forget the `land`s waiting: only dropped when asked by name.
            if keeps_pending {
                let waiting = ctx.queue_view()?;
                if !waiting.is_empty() {
                    return Err(would_drop_queue(&ctx.card.id, &waiting));
                }
            }
            // Without `discard`, a draft is refused below with what to do with it.
            if keeps_pending
                && (discard || held.is_empty())
                && let Some((motive, files)) = waiting_land(&ctx.path())
            {
                return Err(would_drop(&ctx.card.id, &motive, &files));
            }
            if full && !discard && !held.is_empty() {
                return Err(unkept(&ctx.card.id, &held));
            }
            if let Some(photo) = &photo
                && !discard
                && !held.is_empty()
            {
                return Err(unlanded(
                    &ctx.card.id,
                    photo.id.0,
                    &held,
                    &pending,
                    self.no_land(),
                ));
            }
            // The card needs room to be written, and what was asked to be thrown away gives it.
            if full && discard && !ctx.card.main {
                match std::fs::remove_dir_all(ctx.path()) {
                    Ok(()) => deleted = true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                ctx.forget_scan();
            }
            let (agent, task) = (ctx.card.agent.clone(), ctx.card.task.clone());
            let parent_folder = ctx.card.lineage.parent.clone();
            // A sub-agent's folder says goodbye with what it did: the card forgets it right after.
            let finished = parent_folder
                .is_some()
                .then(|| self.child_finished_event(&ctx.card, pending.len()));
            ctx.authorship_forget(None);
            // An unanswered `land` of a replica goes with the task: the next one must not send it.
            ctx.forget_pending();
            // Saved with the card, below.
            ctx.card.queued.clear();
            ctx.drop_queue()?;
            crate::util::crash_point("release_before_save");
            ctx.card.free();
            if let Err(e) = ctx.save() {
                if !no_room(&e) {
                    return Err(e);
                }
                return Err(still_full(&ctx.card.id, deleted, discard));
            }
            crate::util::crash_point("release_after_save");
            ctx.drop_memory();
            self.emit(
                "folder_released",
                json!({
                    "folder": ctx.card.id, "agent": agent, "task": task,
                    "parent_folder": parent_folder,
                    "unlanded": pending.len(),
                }),
            );
            if let Some(data) = finished {
                self.emit("child_finished", data);
            }
            let warnings: Vec<Value> = ctx
                .stuck
                .take()
                .map(|(tx, e)| {
                    let said = json!({
                        "code": "folder_not_updated",
                        "message": tr!(es: "la carpeta no se pudo poner al día con @{tx} (lo que ya entró sigue en el tronco) y se suelta igual: {}", en: "the folder could not be brought up to date with @{tx} (what already landed stays on the trunk) and is released anyway: {}", e.message),
                    });
                    crate::server::kept_error(said, &e)
                })
                .into_iter()
                .collect();
            let Some(photo) = photo else {
                if deleted {
                    return Ok(json!({
                        "folder": ctx.card.id,
                        "photo": null,
                        "unlanded": null,
                        "draft_saved": false,
                        "deleted": true,
                        "warning": lost(&held),
                    }));
                }
                if !unsaved {
                    return Ok(json!({"folder": ctx.card.id, "photo": null, "warnings": warnings}));
                }
                return Ok(json!({
                    "folder": ctx.card.id,
                    "photo": null,
                    "unlanded": null,
                    "draft_saved": false,
                    "warning": msg!(es: "el borrador no se guardó: no cabe en el proyecto. Sus archivos siguen en la carpeta hasta que se vuelva a usar; entonces se apartan junto a ella", en: "the draft was not saved: it does not fit in the project. Its files stay in the folder until it is used again; then they are set aside next to it").get(),
                }));
            };
            let mut released = json!({
                "folder": ctx.card.id,
                "photo": photo.id.0,
                "unlanded": change_summary(&pending, LIST_CAP),
            });
            if !warnings.is_empty() {
                released["warnings"] = Value::Array(warnings);
            }
            if deleted {
                released["deleted"] = json!(true);
                released["warning"] = json!(msg!(es: "no quedaba sitio en el disco: la carpeta se borró para hacerlo", en: "the disk was full: the folder was deleted to make room").get());
            }
            Ok(released)
        }));
        if unsaved {
            self.forget_refused(folder, trial.stored(), false);
        }
        released
    }

    /// `test_result(...)`: stores the raw receipt only when the folder did not change during the run.
    #[allow(clippy::too_many_arguments)]
    pub fn test_result(
        &self,
        folder: &str,
        caller: Option<&str>,
        command: &str,
        exit_code: i64,
        duration_ms: u64,
        before: &str,
        after: &str,
    ) -> Result<Value> {
        let hash_before = jig_types::Hash::from_hex(before)?;
        let hash_after = jig_types::Hash::from_hex(after)?;
        for hash in [&hash_before, &hash_after] {
            if !self.store.contains(hash) {
                return Err(JigError::invalid(
                    tr!(es: "el manifiesto {hash} no existe en el almacén del proyecto", en: "manifest {hash} does not exist in the project’s store"
                    ),
                ));
            }
        }
        if hash_before != hash_after {
            return Ok(json!({"stored": false, "reason": "folder_changed"}));
        }
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            // The server looks at the folder itself: what the client declares must be what is there.
            if ctx.scan()?.hash != hash_before {
                return Ok(json!({"stored": false, "reason": "folder_changed"}));
            }
            let dir = self.receipts_dir().join(hash_before.to_hex());
            std::fs::create_dir_all(&dir)?;
            let receipt = json!({
                // What an agent reports is advisory: it never marks a change `@verde` (review RB2).
                "source": "agent",
                "folder": ctx.card.id,
                "task": ctx.card.task,
                "agent": ctx.card.agent,
                "base_tx": ctx.card.base_tx,
                "command": command,
                "exit_code": exit_code,
                "duration_ms": duration_ms,
                "manifest": hash_before,
                "time": now_ms(),
            });
            let name = format!("{}-{}.json", now_ms(), ctx.card.id);
            jig_fs::write_atomic(
                &dir.join(name),
                &serde_json::to_vec_pretty(&receipt)?,
                jig_fs::WriteOptions::default(),
            )?;
            Ok(json!({"stored": true, "manifest": hash_before}))
        })
    }

    /// `status(folder)`: the folder's draft, conflicts and distance from the trunk.
    pub fn status(&self, folder: &str, caller: Option<&str>, no_photo: bool) -> Result<Value> {
        let saving = self.even_when_full(folder, |ctx| self.status_of(ctx, caller, Some(no_photo)));
        match saving {
            // With no room on the disk it still answers: it only reads, and says what it left out.
            Err(e) if no_room(&e) => {
                self.with_folder_letting_go(folder, false, |ctx| self.status_of(ctx, caller, None))
            }
            other => other,
        }
    }

    /// [`Project::status`]: with `saving` (its `no_photo`) the scan is stored; without it nothing
    /// is written and the folder is not merged with the trunk.
    fn status_of(
        &self,
        ctx: &mut FolderCtx<'_>,
        caller: Option<&str>,
        saving: Option<bool>,
    ) -> Result<Value> {
        ctx.check_owner(caller)?;
        // The scan is recorded as a photo (an unchanged folder reuses the last one): `folders`,
        // `board` and the dashboard read the latest photo and must agree with what `status` just
        // counted (contract F7 §2.5). `no_photo` is for programs that refresh often: they only scan.
        let manifest = match saving {
            Some(true) => ctx.scan_shared()?.manifest,
            Some(false) => ctx.photo_shared("status")?.manifest,
            None => Arc::new(ctx.look()?),
        };
        let base = ctx.draft_base_shared()?;
        let (tip, tip_manifest, cfg) = self.tip_state()?;
        let drafted = draft(&base, &manifest);
        let queued = ctx.queue_view()?;
        let stopped = ctx.queue_stopped();
        // While they wait, the trunk lacks them: joining with it would read as taking them back.
        let waiting = !queued.is_empty() && stopped.is_none();
        // A clean folder whose base is the tip, with nothing marked, has nothing to join: all of
        // what the join reports would come out empty.
        let nothing_to_join =
            waiting || (drafted.is_empty() && ctx.card.marked.is_empty() && base == tip_manifest);
        // A trunk that has not moved since the folder's base joins nothing with a draft either:
        // merging `mine` over `base` with `base` gives `mine`, with nothing to report.
        let trunk_unmoved =
            ctx.card.marked.is_empty() && ctx.card.base_tx == tip.0 && base == tip_manifest;
        // Joining the draft with the trunk reads what the draft holds from the store.
        let (cfg, behind, behind_total, conflicts, joined) = if saving.is_some() && !nothing_to_join
        {
            let cfg = draft_config(&self.store, &base, &manifest, &tip_manifest, &cfg)?;
            if trunk_unmoved {
                (cfg, json!([]), 0, json!([]), json!([]))
            } else {
                let kit = MergeKit::new(&self.store, &cfg)?
                    .by_hand(!self.runs_commands())
                    .following(self);
                let seen = ctx.plan_photo(&manifest, &tip_manifest)?;
                let merged = merge_files(&base, &seen.manifest, &tip_manifest, &kit.merger());
                let mut conflicts = self.conflict_list(ctx.card.base_tx, &merged.conflicts);
                ctx.annotate_marks(&mut conflicts, &seen);
                (
                    cfg,
                    change_list(&diff(&manifest, &merged.merged), LIST_CAP),
                    merged.taken_from_theirs.len(),
                    conflicts,
                    joined_list(&merged.joined),
                )
            }
        } else {
            (cfg, json!([]), 0, json!([]), json!([]))
        };
        let c = &ctx.card;
        let mut status = json!({
            "folder": c.id,
            "path": c.path,
            "project": c.project,
            "state": c.state,
            "task": c.task,
            "agent": c.agent,
            "model": c.model,
            "human": c.human,
            "responsible": c.responsible,
            "identity": {"model": "declared", "human": "declared", "responsible": c.responsible.as_ref().map(|r| if r.verified { "verified" } else { "declared" })},
            "slot": c.slot,
            "port_base": cfg.port_base(c.slot),
            "base_tx": c.base_tx,
            "tip": tip.0,
            "lineage": c.lineage,
            "children": self.children_of(&c.id),
            "draft": change_summary(&drafted, LIST_CAP),
            "overlaps": self.overlap_notices(
                &c.id,
                &cfg,
                &drafted
                    .iter()
                    .map(|d| d.path.as_str().to_string())
                    .collect::<Vec<_>>(),
            )?,
            "behind": behind,
            "behind_total": behind_total,
            "conflicts": conflicts,
            "joined": joined,
            "photos": c.photos.len(),
            "last_photo": c.photos.last().map(|p| p.id.0),
            "commands": {"test": cfg.commands.test, "check": cfg.commands.check, "agent_test": cfg.commands.agent_test, "test_timeout_s": cfg.test_timeout_s(), "agents_test": cfg.verify.agents_test()},
            "notices": cfg
                .notices()
                .into_iter()
                .chain(self.ignored_unconfined(&cfg))
                .collect::<Vec<_>>(),
            "approvals": self.approval_notices(c.agent.as_deref().filter(|_| c.agent_explicit)),
        });
        if ctx.card.main {
            status["main"] = json!(true);
            status["follow"] = json!(ctx.card.follow);
            // Clean again, and the trunk moved while it was not: there may be no other notice.
            if ctx.card.follow && ctx.card.base_tx < tip.0 && drafted.is_empty() {
                crate::main_folder::moved(&self.follow_hook);
            }
            if ctx.card.base_tx < tip.0 {
                let incoming = diff(&base, &tip_manifest);
                let blocked = ctx.blocked_paths(incoming.iter().map(|c| &c.path), &tip_manifest);
                if !blocked.is_empty() {
                    status["blocked"] = json!(blocked);
                    if let Some(notices) = status["notices"].as_array_mut() {
                        notices.push(json!(crate::main_folder::blocked_notice(&blocked)));
                    }
                }
            }
        }
        if !queued.is_empty() {
            status["queued"] = json!(queued);
            if let Some(why) = stopped {
                status["queue_stopped"] = json!(crate::stored::said_again(&why));
            } else if let Some(why) = self.queue_of(&ctx.card).and_then(|q| q.stopped)
                && let Some(notices) = status["notices"].as_array_mut()
            {
                // Still queued, but only a person sends it now.
                notices.push(json!(why));
            }
        }
        self.warn_repeated_in_status(&mut status, saving, &ctx.card, &manifest, &drafted);
        if saving.is_none() {
            let said =msg!(es: "no queda sitio en el disco: esto se leyó sin guardar foto y sin comparar con el tronco. Libera espacio (jig release --discard suelta la carpeta y la borra, con su borrador)", en: "the disk is full: this was read without saving a snapshot and without comparing with the trunk. Free some space (jig release --discard releases the folder and deletes it, draft included)").get();
            status["disk_full"] = json!(true);
            let half = msg!(es: "la carpeta quedó a medio poner al día con el tronco: con sitio, jig sync la termina", en: "the folder was left half brought up to date with the trunk: with room, jig sync finishes it").get();
            if let Some(notices) = status["notices"].as_array_mut() {
                notices.push(json!(said));
                if ctx.stuck.is_some() {
                    notices.push(json!(half));
                }
            }
        }
        Ok(status)
    }

    /// `folders(project)`: every folder with its state and draft size.
    pub fn folders(&self) -> Result<Value> {
        let mut list = Vec::new();
        for card in self.list_cards()? {
            let draft = self.card_draft(&card)?;
            let start = card
                .photos
                .iter()
                .rev()
                .find(|p| p.reason == "start")
                .map_or(card.created_unix_ms, |p| p.time);
            let last_photo = card.photos.last().map(|p| p.time);
            let queue = (!card.queued.is_empty())
                .then(|| self.queue_of(&card))
                .flatten();
            // The main folder first, then stopped queues, then those waiting for the connection.
            let rank = match &queue {
                _ if card.main => 0,
                Some(q) if q.stopped.is_some() => 1,
                Some(_) => 2,
                None => 3,
            };
            let mut row = json!({
                "id": card.id,
                "parent": card.lineage.parent,
                "base": card.base_tx,
                "omitted_paths": draft.len().saturating_sub(40),
                "since_ms": start,
                "seen_ms": last_photo,
                "expires_ms": Value::Null,
                "folder": card.id,
                "path": card.path,
                "state": card.state,
                "task": card.task,
                "agent": card.agent,
                "parent_folder": card.lineage.parent,
                "agent_parent": card.lineage.agent_parent,
                "session": card.lineage.session,
                "subtask": card.lineage.subtask,
                "slot": card.slot,
                "base_tx": card.base_tx,
                "draft_total": draft.len(),
                "photos": card.photos.len(),
                "paths": draft.iter().take(40).map(|c| c.path.as_str()).collect::<Vec<_>>(),
                "model": card.model,
                "human": card.human,
                "responsible": card.responsible,
                "busy_since_ms": start,
                "last_photo_ms": last_photo,
            });
            if card.main {
                row["main"] = json!(true);
                row["follow"] = json!(card.follow);
            }
            if let Some(queue) = queue {
                row["queued"] = json!(queue.view);
                if let Some(why) = queue.stopped {
                    row["queue_stopped"] = json!(why);
                }
            }
            list.push((rank, row));
        }
        list.sort_by_key(|(rank, _)| *rank);
        let mut list: Vec<Value> = list.into_iter().map(|(_, row)| row).collect();
        list.extend(self.presence_rows().iter().map(|r| json!(r)));
        Ok(json!({"project": self.name, "tip": self.store.tip().0, "folders": list}))
    }

    /// `photos(folder)`: the photos of a folder, newest last.
    pub fn photos(&self, folder: &str) -> Result<Value> {
        let card = FolderCard::load(&self.cards_dir(), folder)?;
        let photos: Vec<Value> = card
            .photos
            .iter()
            .map(|p| {
                let files = self.store.read_manifest(&p.manifest).map(|m| m.len()).ok();
                json!({"photo": p.id.0, "time": p.time, "reason": p.reason, "files": files})
            })
            .collect();
        Ok(json!({"folder": card.id, "photos": photos}))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jig_types::{Author, Entry, EntryKind, TxKind, TxRecord};

    type Hook = Box<dyn FnOnce(&Project)>;
    // Runs once in `sync`, after the join is computed and before conflict marks are written: the
    // moment another agent's `land` could slip in between the two steps. Per thread: a global hook
    // would be taken by any other test's `sync`.
    thread_local! {
        static BETWEEN: std::cell::Cell<Option<Hook>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn between_sync_and_marks(p: &Project) {
        if let Some(hook) = BETWEEN.take() {
            hook(p);
        }
    }

    const NINE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n";

    #[test]
    fn why_of_a_draft_tells_unlanded_lines_from_the_trunk_change_of_the_rest() {
        let s = setup();
        let mine = format!("nueva\n{}", NINE.replace("l5", "MIO"));
        std::fs::write(s.dir.join("doc.txt"), mine).unwrap();
        let why = |line| {
            s.project
                .why_draft(&s.folder, Some("a1"), "doc.txt", Some(line))
                .unwrap()
        };
        for draft in [1, 6] {
            let out = why(draft);
            assert_eq!(out["line"]["draft"], true, "{out}");
            assert!(out["line"]["tx"].is_null(), "{out}");
        }
        // Line 7 of the draft is line 6 of the trunk.
        let out = why(7);
        assert_eq!(out["line"]["tx"], 1, "{out}");
        assert_eq!(out["line"]["line"], 7, "{out}");
        assert_eq!(out["line"]["text"], "l6", "{out}");
        assert!(out["line"].get("draft").is_none(), "{out}");
    }

    #[test]
    fn status_without_a_photo_sees_the_draft_and_records_nothing() {
        let s = setup();
        let photos = || {
            s.project.photos(&s.folder).unwrap()["photos"]
                .as_array()
                .unwrap()
                .len()
        };
        let before = photos();
        let quiet = s.project.status(&s.folder, Some("a1"), true).unwrap();
        assert!(quiet["draft"].to_string().contains("doc.txt"), "{quiet}");
        assert_eq!(photos(), before);
        s.project.status(&s.folder, Some("a1"), false).unwrap();
        assert_eq!(photos(), before + 1);
    }

    fn tree(store: &jig_store::Store, files: &[(&str, &str)]) -> Manifest {
        let mut m = Manifest::new();
        for (p, t) in files {
            let entry = Entry {
                mode: None,
                kind: EntryKind::File { executable: false },
                hash: store.put_bytes(t.as_bytes()).unwrap(),
                size: t.len() as u64,
            };
            m.entries.insert(RelPath::new(p).unwrap(), entry);
        }
        m
    }

    /// Appends the trunk record `id` that leaves exactly `files`.
    fn trunk_goes_to(p: &Project, id: u64, files: &[(&str, &str)]) {
        let (_, from) = p.store.tip_manifest().unwrap();
        let to = tree(&p.store, files);
        p.store.sync_blobs().unwrap();
        let record = TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: p.store.put_manifest(&to).unwrap(),
            changes: diff(&from, &to),
            kind: if id == 1 {
                jig_types::TxKind::Import
            } else {
                TxKind::Land
            },
            motive: "otro".into(),
            task: String::new(),
            author: Author {
                agent: "otro".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 0,
            dossier: Default::default(),
        };
        p.store.append(&record).unwrap();
    }

    struct Setup {
        _home: tempfile::TempDir,
        _work: tempfile::TempDir,
        project: Project,
        folder: String,
        dir: std::path::PathBuf,
    }

    /// A trunk @1 with `doc.txt` (nine lines) and a folder at @1 where the agent changed line 5.
    fn setup() -> Setup {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        trunk_goes_to(&project, 1, &[("doc.txt", NINE)]);
        let started = project.start("tarea", Some("a1"), None).unwrap();
        let folder = started["folder"].as_str().unwrap().to_string();
        let dir = std::path::PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(dir.join("doc.txt"), NINE.replace("l5", "MIO")).unwrap();
        Setup {
            _home: home,
            _work: work,
            project,
            folder,
            dir,
        }
    }

    fn paths(result: &Value) -> Vec<String> {
        result["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["path"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn listing_folders_again_reads_no_manifest_and_still_sees_a_new_edit() {
        let s = setup();
        s.project.photo(&s.folder, Some("a1"), "t").unwrap();
        let first = s.project.folders().unwrap();
        let read = s.project.store.manifest_reads();
        let again = s.project.folders().unwrap();
        assert_eq!(again["folders"], first["folders"]);
        s.project.busy_zones("otra").unwrap();
        assert_eq!(s.project.store.manifest_reads(), read);
        std::fs::write(s.dir.join("otro.txt"), "nuevo\n").unwrap();
        s.project.photo(&s.folder, Some("a1"), "t").unwrap();
        assert_eq!(s.project.folders().unwrap()["folders"][0]["draft_total"], 2);
    }

    /// A `land` that entered as sent never writes into the folder: a trunk whose tree is the
    /// folder's base moves the number of the base, anything else in it leaves the folder where it
    /// was, and until the copy holds what was landed no `sync` joins with it.
    #[test]
    fn a_land_that_entered_as_sent_leaves_the_folder_as_it_is() {
        let s = setup();
        let rebases = || crate::project::REBASES.with(std::cell::Cell::get);
        let after_land = |tx: u64| {
            s.project
                .with_folder(&s.folder, |ctx| {
                    let mut said = json!({});
                    ctx.card.landed_tx = tx;
                    ctx.stay_after_land(true, &mut said)?;
                    ctx.save()?;
                    Ok((ctx.card.base_tx, said["base_tx"].as_u64()))
                })
                .unwrap()
        };
        trunk_goes_to(&s.project, 2, &[("doc.txt", NINE)]);
        let before = rebases();
        assert_eq!(after_land(2), (2, None));
        trunk_goes_to(&s.project, 3, &[("doc.txt", NINE), ("otro.txt", "x\n")]);
        assert_eq!(after_land(4), (2, Some(2)));
        assert_eq!(rebases(), before);
        assert!(!s.dir.join("otro.txt").exists());
        assert!(s.project.sync(&s.folder, Some("a1"), false).is_err());
        trunk_goes_to(&s.project, 4, &[("doc.txt", NINE), ("otro.txt", "x\n")]);
        assert_eq!(
            s.project.sync(&s.folder, Some("a1"), false).unwrap()["base_tx"],
            4
        );
        assert!(s.dir.join("otro.txt").exists());
    }

    #[test]
    fn a_sync_writes_only_when_the_trunk_has_something_new() {
        let s = setup();
        let rebases = || crate::project::REBASES.with(std::cell::Cell::get);
        let sync = || s.project.sync(&s.folder, Some("a1"), false).unwrap();
        let before = rebases();
        let quiet = sync();
        assert_eq!(rebases(), before);
        assert_eq!((&quiet["base_tx"], &quiet["draft"]), (&json!(1), &json!(1)));
        assert_eq!(quiet["entered"]["total"], 0);
        assert_eq!(sync(), quiet);
        trunk_goes_to(&s.project, 2, &[("doc.txt", NINE), ("otro.txt", "x\n")]);
        let brought = sync();
        assert_eq!(rebases(), before + 1);
        assert_eq!(brought["base_tx"], 2);
        assert_eq!(
            std::fs::read_to_string(s.dir.join("otro.txt")).unwrap(),
            "x\n"
        );
    }

    #[test]
    fn release_of_unlanded_work_is_refused_until_it_is_discarded() {
        let s = setup();
        let edited = std::fs::read_to_string(s.dir.join("doc.txt")).unwrap();
        let refused = s.project.release(&s.folder, Some("a1")).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unlanded);
        assert!(refused.message.contains("doc.txt"), "{}", refused.message);
        assert!(refused.message.contains("--discard"), "{}", refused.message);
        assert_eq!(refused.details["unlanded"]["total"], 1);
        let photos = s.project.photos(&s.folder).unwrap();
        assert_eq!(
            photos["photos"].as_array().unwrap().last().unwrap()["photo"],
            refused.details["photo"]
        );
        assert_eq!(s.project.folders().unwrap()["folders"][0]["state"], "busy");
        assert_eq!(
            std::fs::read_to_string(s.dir.join("doc.txt")).unwrap(),
            edited
        );
        let gone = s.project.release_discarding(&s.folder, Some("a1")).unwrap();
        assert_eq!(gone["unlanded"]["total"], 1);
        assert_eq!(s.project.folders().unwrap()["folders"][0]["state"], "free");
    }

    #[test]
    fn release_does_not_drop_a_land_that_waits_for_its_answer() {
        let s = setup();
        std::fs::create_dir_all(s.dir.join(".jig")).unwrap();
        let waiting = s.dir.join(".jig/pending.json");
        let saved = json!({"id": "r1", "sent": [],
            "args": {"motive": "kept", "files": [{"path": "doc.txt"}]}});
        std::fs::write(&waiting, saved.to_string()).unwrap();
        let refused = (s.project.release_with(&s.folder, Some("a1"), true)).unwrap_err();
        assert_eq!(refused.details["reason"], "pending_land");
        for part in ["kept", "doc.txt", "--drop-pending"] {
            assert!(refused.message.contains(part), "{}", refused.message);
        }
        assert!(waiting.is_file());
        std::fs::remove_file(&waiting).unwrap();
        let gone = s.project.release_with(&s.folder, Some("a1"), true).unwrap();
        assert_eq!(gone["folder"], s.folder.as_str());
    }

    #[test]
    fn release_of_a_folder_without_a_draft_needs_nothing_else() {
        let s = setup();
        std::fs::write(s.dir.join("doc.txt"), NINE).unwrap();
        std::fs::write(s.dir.join("nota.md"), "apuntes\n").unwrap();
        let gone = s.project.release(&s.folder, Some("a1")).unwrap();
        assert_eq!(gone["folder"], s.folder.as_str());
    }

    #[test]
    fn a_land_between_the_join_and_the_marks_does_not_leave_marks_outside_the_conflict_list() {
        let s = setup();
        // @2 does not touch doc.txt: at that tip the join has no conflict.
        trunk_goes_to(&s.project, 2, &[("doc.txt", NINE), ("otro.txt", "x\n")]);
        // Another agent lands @3 (line 5 changed) after `sync` read @2 and before it marks files.
        BETWEEN.set(Some(Box::new(|p: &Project| {
            let theirs = NINE.replace("l5", "SUYO");
            trunk_goes_to(p, 3, &[("doc.txt", &theirs), ("otro.txt", "x\n")]);
        })));
        let result = s.project.sync(&s.folder, Some("a1"), false).unwrap();
        assert_eq!(result["tip"], 2, "the join is of the tip it read");
        let text = std::fs::read_to_string(s.dir.join("doc.txt")).unwrap();
        let marked = crate::conflict_marks::has_marks(text.as_bytes());
        assert_eq!(
            marked,
            paths(&result).contains(&"doc.txt".to_string()),
            "a file has marks exactly when the answer lists it as a conflict: {text}"
        );
        assert!(!marked, "no conflict at @2, so no marks: {text}");
        assert_eq!(
            result["base_tx"], 2,
            "the folder's base is the tip it joined"
        );
        assert_eq!(text, NINE.replace("l5", "MIO"));
        // The next sync sees @3 and marks it, now listed.
        let again = s.project.sync(&s.folder, Some("a1"), false).unwrap();
        assert_eq!(again["tip"], 3);
        assert_eq!(paths(&again), vec!["doc.txt".to_string()]);
        assert_eq!(again["conflicts"][0]["marks"], "marked");
        let text = std::fs::read_to_string(s.dir.join("doc.txt")).unwrap();
        assert!(crate::conflict_marks::has_marks(text.as_bytes()));
    }

    #[test]
    fn land_refuses_a_file_that_still_has_the_marks_jig_wrote() {
        let s = setup();
        trunk_goes_to(&s.project, 2, &[("doc.txt", &NINE.replace("l5", "SUYO"))]);
        let result = s.project.sync(&s.folder, Some("a1"), false).unwrap();
        assert_eq!(result["conflicts"][0]["marks"], "marked");
        // The trunk goes back to the base text: the file no longer clashes by itself, but it
        // still carries the marks, and `land` must not take them in.
        trunk_goes_to(&s.project, 3, &[("doc.txt", NINE)]);
        let err = s
            .project
            .land("r1", &s.folder, Some("a1"), "con marcas", false, false)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert_eq!(err.details["reason"], "marks_left");
        assert_eq!(s.project.store.tip(), TxId(3), "nothing entered");
    }
}

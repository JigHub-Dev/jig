//! Creating, deleting and following the import of whole projects by protocol (petitions IN1, IN2, IN4).
//!
//! `project_create` writes `@1` from files sent inline, so the caller needs no disk in common with
//! `jigd`. `project_delete` removes a project for good: it asks for the name written again, refuses
//! while anybody works in it and takes a verified backup first. `import_status` says how far a
//! running `git_import` is, which is the only way to see a project before it appears.

// lang:begin

use jig_fs::os::OpenOptionsExt;
use jig_types::{msg, tr};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use jig_store::{BackupOptions, Store};
use jig_types::{Author, ErrorCode, JigError, RelPath, TxKind};
use serde_json::{Value, json};

use crate::card::FolderState;
use crate::expect::{ExpectHead, check_head};
use crate::project::Project;
use crate::server::{Server, import_tree};
use crate::trunks::CREATING_TRUNK;
use crate::util::{Args, Result, busy, lock, now_ms};

/// Where the backups `project_delete` takes are kept, inside the jig home.
pub(crate) const DELETE_BACKUPS: &str = "backups-before-delete";
/// How long `project_delete` waits for the background work of a project to let go.
const QUIET_WAIT: Duration = Duration::from_secs(5);
/// Finished imports remembered for `import_status`.
const IMPORTS_KEPT: usize = 200;

/// How far one `git_import` is.
#[derive(Debug, Clone)]
pub(crate) struct ImportProgress {
    state: &'static str,
    done: u64,
    total: u64,
    started_ms: u64,
    finished_ms: Option<u64>,
    error: Option<Value>,
}

/// The imports this server has run since it started, by project name.
#[derive(Debug, Default)]
pub(crate) struct Imports(Mutex<HashMap<String, ImportProgress>>);

impl Imports {
    /// Registers a running import; `Busy` when one is already running under that name.
    pub(crate) fn begin(&self, name: &str) -> Result<()> {
        let mut map = lock(&self.0);
        if map.get(name).is_some_and(|p| p.state == "importing") {
            return Err(busy(
                tr!(es: "ya se está importando {name}", en: "{name} is already being imported"),
            ));
        }
        if map.len() >= IMPORTS_KEPT {
            map.retain(|_, p| p.state == "importing");
        }
        map.insert(
            name.to_string(),
            ImportProgress {
                state: "importing",
                done: 0,
                total: 0,
                started_ms: now_ms(),
                finished_ms: None,
                error: None,
            },
        );
        Ok(())
    }

    pub(crate) fn step(&self, name: &str, done: u64, total: u64) {
        if let Some(p) = lock(&self.0).get_mut(name) {
            (p.done, p.total) = (done, total);
        }
    }

    pub(crate) fn finish(&self, name: &str, outcome: &Result<Value>) {
        if let Some(p) = lock(&self.0).get_mut(name) {
            p.finished_ms = Some(now_ms());
            match outcome {
                Ok(_) => p.state = "done",
                Err(e) => {
                    p.state = "failed";
                    let said = json!({"code": e.code, "message": e.message});
                    p.error = Some(crate::server::kept_error(said, e));
                }
            }
        }
    }

    fn get(&self, name: &str) -> Option<ImportProgress> {
        lock(&self.0).get(name).cloned()
    }

    fn forget(&self, name: &str) {
        lock(&self.0).remove(name);
    }
}

/// Takes `mutex` before `deadline`, or answers `Busy` naming what holds it.
fn lock_before<'a>(
    mutex: &'a Mutex<()>,
    deadline: Instant,
    what: &str,
) -> Result<MutexGuard<'a, ()>> {
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(busy(
                    tr!(es: "{what}; vuelve a intentar", en: "{what}; try again"),
                ));
            }
        }
    }
}

/// Writes the files of a `project_create` request below `dir`, refusing anything that would leave it.
fn write_inline_files(dir: &Path, files: &[Value]) -> Result<()> {
    for (i, file) in files.iter().enumerate() {
        let raw = file["path"].as_str().ok_or_else(|| {
            JigError::invalid(
                tr!(es: "el archivo {} no tiene 'path'", en: "file {} has no 'path'", i + 1),
            )
        })?;
        let path = RelPath::new(raw)?;
        if path.reaches_rename_temp() {
            return Err(JigError::invalid(
                tr!(es: "{raw}: jig reserva ese nombre para renombrar directorios", en: "{raw}: jig reserves that name to rename directories"
                ),
            ));
        }
        if path.as_str().split('/').any(jig_types::is_jig_dir_name) {
            return Err(JigError::invalid(
                tr!(es: "{raw}: .jig es la carpeta de control de jig", en: "{raw}: .jig is jig’s control folder"
                ),
            ));
        }
        let bytes = match (file["content"].as_str(), file["content_base64"].as_str()) {
            (Some(text), None) => text.as_bytes().to_vec(),
            (None, Some(data)) => base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| {
                    JigError::invalid(tr!(es: "{raw}: content_base64 no es base64 ({e})", en: "{raw}: content_base64 is not base64 ({e})"))
                })?,
            _ => {
                return Err(JigError::invalid(tr!(es: "{raw}: pon 'content' o 'content_base64' (uno de los dos)", en: "{raw}: give 'content' or 'content_base64' (one of the two)"
                )));
            }
        };
        let dest = dir.join(path.as_str());
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mode = if file["executable"].as_bool() == Some(true) {
            0o755
        } else {
            0o644
        };
        // `create_new`: the same path twice (or two that differ only in case) is an error, not a
        // silent overwrite.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&dest)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => JigError::invalid(
                    tr!(es: "{raw}: la ruta está repetida", en: "{raw}: the path is repeated"),
                ),
                _ => e.into(),
            })?;
        out.write_all(&bytes)?;
        // The umask of the server must not decide the mode of a file of the project.
        jig_fs::os::set_mode(&dest, mode)?;
    }
    Ok(())
}

/// What is kept of `backups-before-delete`: the `[server] delete_backups_*` keys of `jigd.toml` (0:
/// that limit is off). Those backups count in no project's quota, so this is what bounds them.
#[derive(Debug, Clone, Copy)]
pub struct DeleteBackups {
    /// Days a backup is kept.
    pub keep_days: u64,
    /// Most backups kept.
    pub max: u64,
    /// Most megabytes they take together.
    pub max_mb: u64,
}

impl Default for DeleteBackups {
    fn default() -> DeleteBackups {
        DeleteBackups {
            keep_days: 7,
            max: 20,
            max_mb: 2048,
        }
    }
}

/// The bytes of the files below `dir`, links not followed.
pub(crate) fn bytes_below(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => bytes_below(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Who owned the project of each backup of a deletion still kept under `home`, when it can be read,
/// and what the backup takes on disk: `[net.limits]` counts it until it goes.
pub(crate) fn kept_backups(home: &Path) -> Result<Vec<(Option<crate::project::Owner>, u64)>> {
    let dest = home.join(DELETE_BACKUPS);
    let kept = jig_store::list_backups(&dest)?.into_iter();
    Ok(kept
        .map(|(dir, manifest)| {
            let at = dest.join(dir);
            let owner = manifest.projects.first().and_then(|p| {
                crate::project::owner_of(&at.join("projects").join(&p.name))
                    .ok()
                    .flatten()
            });
            (owner, bytes_below(&at))
        })
        .collect())
}

impl DeleteBackups {
    /// Whether a backup of `bytes` alone is over `max_mb`, so that none is kept.
    fn over_cap(&self, bytes: u64) -> bool {
        self.max_mb > 0 && bytes > self.max_mb.saturating_mul(1 << 20)
    }

    /// When a backup made at `created_ms` expires; `None` when age does not limit them.
    fn expires_ms(&self, created_ms: u64) -> Option<u64> {
        (self.keep_days > 0)
            .then(|| created_ms.saturating_add(self.keep_days.saturating_mul(24 * 3600 * 1000)))
    }

    /// The backups of deleted projects, oldest first: those of `project` only, when given, and of
    /// the names that start with `prefix`.
    fn list(&self, home: &Path, project: Option<&str>, prefix: Option<&str>) -> Result<Vec<Value>> {
        let dest = home.join(DELETE_BACKUPS);
        let mut out = Vec::new();
        for (dir, manifest) in jig_store::list_backups(&dest)? {
            // `project_delete` backs up one project at a time.
            let Some(name) = manifest.projects.first().map(|p| p.name.as_str()) else {
                continue;
            };
            if project.is_some_and(|p| p != name) || prefix.is_some_and(|p| !name.starts_with(p)) {
                continue;
            }
            out.push(json!({
                "project": name,
                "bytes": bytes_below(&dest.join(&dir)),
                "created_ms": manifest.created_unix_ms,
                "expires_ms": self.expires_ms(manifest.created_unix_ms),
            }));
        }
        Ok(out)
    }

    /// Removes the backups under `home` past a limit, oldest first. The newest one is only removed
    /// for its age: a delete just made keeps its way back whatever it weighs. Returns how many.
    pub(crate) fn prune(&self, home: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(home.join(DELETE_BACKUPS)) else {
            return 0;
        };
        // Only finished backups: one in progress is a hidden `.partial` directory.
        let mut found: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("jig-backup-"))
            .filter_map(|e| {
                let meta = e.metadata().ok().filter(|m| m.is_dir())?;
                Some((meta.modified().ok()?, e.path()))
            })
            .collect();
        found.sort_by(|a, b| b.cmp(a));
        let age = Duration::from_secs(self.keep_days.saturating_mul(24 * 3600));
        let max_bytes = self.max_mb.saturating_mul(1 << 20);
        let (mut kept, mut bytes, mut removed) = (0u64, 0u64, 0usize);
        for (made, path) in found {
            let old = self.keep_days > 0 && made.elapsed().is_ok_and(|since| since >= age);
            let size = bytes_below(&path);
            let over = kept > 0
                && ((self.max > 0 && kept >= self.max)
                    || (self.max_mb > 0 && bytes.saturating_add(size) > max_bytes));
            if !old && !over {
                kept += 1;
                bytes = bytes.saturating_add(size);
            } else if std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

/// Removes the directory of a folder card when it is where jig puts it (its name is the card's id).
fn remove_folder(path: &str, id: &str) -> Result<()> {
    let path = Path::new(path);
    if path.file_name().and_then(|n| n.to_str()) != Some(id) {
        return Ok(());
    }
    remove_if_there(path)
}

/// Removes `<root>/<key>`, everything jig keeps there for a project: only that exact directory, never
/// through a link (one at that place is left alone and reported; those inside are not followed).
fn remove_work_dir(root: &Path, key: &str) -> Result<()> {
    let mut parts = Path::new(key).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return Err(JigError::invalid(
            tr!(es: "no se borra: {key} no es un nombre de proyecto", en: "not deleted: {key} is not a project name"
            ),
        ));
    }
    let dir = root.join(key);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => remove_if_there(&dir),
        Ok(_) => Err(JigError::invalid(tr!(es: "{} no es una carpeta (¿un enlace?): no se toca", en: "{} is not a folder (a link?): it is left alone",
            dir.display()
        ))
        .server_path(&dir)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

impl Server {
    /// `project_create(project, files?, agent?)`: a new project whose `@1` holds exactly `files`.
    pub(crate) fn project_create(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        if !request_id.is_empty()
            && let Some(replayed) = self.replay_import(request_id, name)?
        {
            return Ok(replayed);
        }
        let files = match args.0.get("files") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(list)) => list.clone(),
            Some(_) => {
                return Err(JigError::invalid(
                    msg!(es: "'files' debe ser una lista", en: "'files' must be a list").get(),
                ));
            }
        };
        let given = |key: &str| -> Result<Option<String>> {
            Ok(args
                .opt_str(key)?
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string))
        };
        let author = Author {
            agent: given("agent")?.unwrap_or_else(|| "jig".into()),
            model: given("model")?,
            human: given("human")?,
            responsible: crate::caller::responsible_of(args)?,
        };
        let staged = Store::stage(&self.home, name)?;
        let staging = staged.dir().to_path_buf();
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let scratch = self.home.join(format!(
            ".create-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let built = (|| -> Result<_> {
            std::fs::create_dir_all(&scratch)?;
            write_inline_files(&scratch, &files)?;
            let slot = self.prepare_new(&staged, args)?;
            crate::project::init_kit_language(staged.dir())?;
            let (count, manifest, excluded, _) = import_tree(
                &staged,
                &scratch,
                false,
                TxKind::Import,
                // Stored as the reason of the first change.
                // lang:end
                "proyecto creado",
                // lang:begin
                author,
                self.widens_filter(),
                self.intake.tree_caps(),
            )?;
            // What the server would ignore or leave out must not vanish in silence.
            if excluded.0 > 0 {
                return Err(JigError::invalid(tr!(es: "{} archivo(s) no pueden entrar (solo entra código fuente)", en: "{} file(s) cannot land (only source code lands)",
                    excluded.0
                ))
                .with_details(json!({"reason": "not_source", "files": excluded.1})));
            }
            let stored = staged.read_manifest(&manifest)?;
            let missing: Vec<&str> = files
                .iter()
                .filter_map(|f| f["path"].as_str())
                .filter(|p| RelPath::new(p).is_ok_and(|p| !stored.entries.contains_key(&p)))
                .take(10)
                .collect();
            if !missing.is_empty() {
                return Err(JigError::invalid(
                    tr!(es: "estos archivos quedarían fuera por las reglas de exclusión: {}", en: "these files would be left out by the exclusion rules: {}",
                        missing.join(", ")
                    ),
                ));
            }
            Ok((count, manifest, slot))
        })();
        let _ = std::fs::remove_dir_all(&scratch);
        let (count, manifest, _slot) = match built {
            Ok(done) => done,
            Err(e) => {
                drop(staged);
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        let response = json!({"project": name, "tx": 1, "files": count, "manifest": manifest});
        self.publish_import(request_id, name, staged, response)
    }

    /// `import_status(project)`: where the `git_import` of that name stands.
    pub(crate) fn import_status(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        if let Some(p) = self.imports.get(name) {
            return Ok(json!({
                "project": name, "state": p.state, "done": p.done, "total": p.total,
                "started_ms": p.started_ms, "finished_ms": p.finished_ms, "error": p.error,
            }));
        }
        let state = match self.project(name) {
            Ok(_) => "done",
            Err(_) => "unknown",
        };
        Ok(json!({"project": name, "state": state}))
    }

    /// `usage(project?, prefix?)`: what a project takes, and the backups kept of deleted projects.
    /// Without `project` only those backups, of every name (over the network that asks `all:read`).
    pub(crate) fn usage_op(&self, args: &Args<'_>) -> Result<Value> {
        let prefix = args.opt_str("prefix")?;
        let Some(name) = args.opt_str("project")? else {
            // A folder gives a network token the scope of its project, never the list of them all.
            if args.0.get("folder").is_some_and(|f| !f.is_null()) {
                return Err(JigError::missing_argument("project"));
            }
            let backups = self.delete_backups.list(&self.home, None, prefix)?;
            return Ok(json!({ "delete_backups": backups }));
        };
        // `name~trunk` is another trunk of `name`; the backup is of the whole project.
        let base = name.split_once('~').map_or(name, |(base, _)| base);
        let backups = self.delete_backups.list(&self.home, Some(base), prefix)?;
        let mut view = match self.project(name) {
            Ok(project) => project.usage_view()?,
            // A deleted project still answers for what is kept of it.
            Err(e) if e.code == ErrorCode::NotFound && !backups.is_empty() => {
                json!({ "project": name })
            }
            Err(e) => return Err(e),
        };
        view["delete_backups"] = Value::Array(backups);
        Ok(view)
    }

    /// `project_delete(project, confirm, expect_head?, force_pending?)`: backs the project up and removes it, freeing its name.
    pub(crate) fn project_delete(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        if args.opt_str("confirm")? != Some(name) {
            return Err(JigError::invalid(tr!(es: "borrar un proyecto es irreversible: repite su nombre en 'confirm' (confirm: \"{name}\")", en: "deleting a project is irreversible: repeat its name in 'confirm' (confirm: \"{name}\")"
            ))
            .with_details(json!({"reason": "confirm_required", "project": name})));
        }
        let expect_head = ExpectHead::parse(args)?;
        let force_pending = args.flag("force_pending");
        let root = self.project(name)?;
        // No trunk is born between the list of instances below and the removal.
        let _creating = lock(&CREATING_TRUNK);
        let prefix = format!("{name}~");
        let instances: Vec<(String, Arc<Project>)> = self
            .projects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(k, _)| *k == name || k.starts_with(&prefix))
            .map(|(k, p)| (k.clone(), Arc::clone(p)))
            .collect();

        // No folder is handed out on any trunk while this is held.
        let _family = lock(&root.family.alloc);
        let deadline = Instant::now() + QUIET_WAIT;
        let mut quiet = Vec::new();
        for (_, p) in &instances {
            if lock(&p.ext.verify.running).is_some() {
                return Err(busy(tr!(es: "el verificador de {name} está corriendo: cancélalo (jig verify --cancel) y vuelve a intentar", en: "the verifier of {name} is running: cancel it (jig verify --cancel) and try again"
                )).with_next("jig verify --cancel"));
            }
            if p.ext.repair.busy() {
                return Err(busy(
                    tr!(es: "hay una reparación en marcha en {name}", en: "a repair is running in {name}"),
                ));
            }
            quiet.push(lock_before(
                &p.tick,
                deadline,
                msg!(es: "el verificador está ocupado", en: "the verifier is busy").get(),
            )?);
            quiet.push(lock_before(
                p.search.update_lock(),
                deadline,
                msg!(es: "el índice de búsqueda está trabajando", en: "the search index is working").get(),
            )?);
        }
        // From here until the project is gone no trunk moves and no change is held: what the
        // check below reads is what gets deleted. The verifier is already out (`tick`).
        let turns: Vec<_> = instances.iter().map(|(_, p)| p.approval_turn()).collect();
        let mut held: Vec<_> = turns.iter().map(|t| lock(t)).collect();
        held.extend(instances.iter().map(|(_, p)| lock(&p.commit)));
        // Deleting takes every trunk with it.
        for (_, p) in &instances {
            p.admit_writer()?;
        }
        if let Some(expected) = &expect_head {
            check_head(name, expected, &instances, force_pending)?;
        }
        let mut folders = Vec::new();
        for (_, p) in &instances {
            folders.extend(p.list_cards()?);
        }
        let working: Vec<&str> = folders
            .iter()
            // The main folder does not hold the project: it is separated, its files stay.
            .filter(|c| c.state != FolderState::Free && !c.main)
            .map(|c| c.id.as_str())
            .collect();
        if !working.is_empty() {
            return Err(JigError::new(
                jig_types::ErrorCode::Conflict,
                tr!(es: "{name} tiene carpetas ocupadas ({}): entra o libera su trabajo antes de borrarlo", en: "{name} has busy folders ({}): land or release their work before deleting it",
                    working.join(", ")
                ),
            )
            .with_details(json!({"reason": "busy_folders", "folders": working})));
        }

        let set_retired = |value: bool| {
            for (_, p) in &instances {
                p.retired.store(value, Ordering::SeqCst);
            }
        };
        // Before it goes: an exception left behind would be for nothing, but must not stay.
        if let Some(id) = &root.store.info().project_id {
            self.forget_runner_exceptions(id)?;
        }
        // Read while the store is there: what taking jig out of the main folder needs.
        let main_tip = match folders.iter().any(|c| c.main) {
            true => root.tip_state().ok(),
            false => None,
        };
        set_retired(true);
        // A collection that is removing files looks at the mark before each few.
        drop(lock(&root.family.removing));
        let removed = self.back_up_and_remove(name, &instances);
        let (backup, created_ms, trash) = match removed {
            Ok(done) => done,
            Err(e) => {
                set_retired(false);
                return Err(e);
            }
        };

        // From here the project no longer exists; what is left over is reported, never fatal.
        let mut warnings = Vec::new();
        let mut note = |r: Result<()>| {
            if let Err(e) = r {
                warnings.push(e.message);
            }
        };
        note(remove_if_there(&trash));
        // A new project of this name must not find what was uploaded for the old one.
        note(remove_if_there(&self.home.join("uploads").join(name)));
        // A backup that alone is over the cap is not kept; the older ones stay.
        let bytes = bytes_below(Path::new(&backup));
        let over_cap = self.delete_backups.over_cap(bytes);
        if over_cap {
            note(remove_if_there(Path::new(&backup)));
        }
        for (key, p) in &instances {
            note(remove_if_there(&p.mirror_dir()));
            note(remove_if_there(
                &p.mirror_dir_as(jig_git::ObjectFormat::Sha256),
            ));
            note(remove_if_there(&self.home.join("search").join(key)));
            for card in folders.iter().filter(|c| !c.main) {
                note(remove_folder(&card.path, &card.id));
            }
            note(remove_work_dir(&p.work_default, key));
        }
        self.imports.forget(name);
        self.delete_backups.prune(&self.home);
        // Whoever waited on these finds the project retired and writes nothing.
        drop(held);
        drop(quiet);
        for (key, _) in &instances {
            crate::history::drop_uploads_of_deleted(&self.home, key);
        }
        // After the commit locks are let go: it waits for the folder.
        if let Some((_, tip, cfg)) = &main_tip {
            for card in folders.iter().filter(|c| c.main) {
                note(root.leave_main_folder(card.clone(), cfg, tip));
            }
        }
        for (_, p) in &instances {
            // Wakes the background threads so that they see the project is gone and end.
            p.search_notify();
            p.verify_notify();
            p.approvals_retry_later();
        }
        let kept = (!over_cap).then_some(backup.as_str());
        let skipped = over_cap.then_some("over_cap");
        self.log_event(json!({
            "event": "project_deleted", "project": name, "backup": kept,
            "backup_skipped": skipped, "agent": args.opt_str("agent")?,
        }));
        let next = match kept {
            Some(path) => {
                tr!(es: "el nombre queda libre; para recuperarlo: jig restore {path} <hogar nuevo>", en: "the name is free; to recover it: jig restore {path} <new home>")
            }
            None => msg!(es: "el nombre queda libre; no se guardó copia (supera delete_backups_max_mb): no se puede recuperar", en: "the name is free; no copy was kept (over delete_backups_max_mb): it cannot be recovered").get().to_string(),
        };
        Ok(json!({
            "project": name,
            "deleted": true,
            "backup": kept.map(|path| json!({
                "path": path,
                "bytes": bytes,
                "expires_ms": self.delete_backups.expires_ms(created_ms),
            })),
            "backup_skipped": skipped,
            "warnings": warnings,
            "next": next,
        }))
    }

    /// The backup, then the project out of the registry and out of `projects/`. Returns the backup's
    /// directory, when it was made, and where the store was moved to. Changes nothing when it fails.
    fn back_up_and_remove(
        &self,
        name: &str,
        instances: &[(String, Arc<Project>)],
    ) -> Result<(String, u64, PathBuf)> {
        let dest = self.home.join(DELETE_BACKUPS);
        let report = jig_store::backup(
            &self.home,
            &dest,
            &BackupOptions {
                projects: vec![name.to_string()],
                quick: false,
                keep: None,
                full: false,
            },
        )?;
        let mut projects = self.projects.write().unwrap_or_else(|e| e.into_inner());
        let all = self.home.join("projects");
        let trash = all.join(format!(".deleted-{name}-{}", now_ms()));
        std::fs::rename(all.join(name), &trash)?;
        // The rename already happened: a failed sync must not report that nothing changed.
        let _ = jig_fs::sync_dir(&all);
        for (key, _) in instances {
            projects.remove(key);
            lock(&self.broken).remove(key);
        }
        // While the registry is still held: a new project of this name is born after this.
        self.record_deleted(instances.iter().map(|(key, _)| key.as_str()));
        let dir = report.dir.to_string_lossy().into_owned();
        Ok((dir, report.manifest.created_unix_ms, trash))
    }
}
// lang:end

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn call(server: &Server, id: &str, op: &str, args: Value) -> Value {
        let line = json!({"id": id, "op": op, "args": args}).to_string();
        server.handle_line(line.as_bytes())
    }

    fn create_and_delete(server: &Server, i: usize) -> PathBuf {
        let files = json!([{"path": "a.txt", "content": "uno\n"}]);
        let p = json!({"project": "demo", "files": files});
        assert_eq!(
            call(server, &format!("c{i}"), "project_create", p)["ok"],
            true
        );
        let p = json!({"project": "demo", "confirm": "demo"});
        let deleted = call(server, &format!("d{i}"), "project_delete", p);
        let path = deleted["result"]["backup"]["path"].as_str();
        PathBuf::from(path.unwrap_or_else(|| panic!("the delete kept no backup: {deleted}")))
    }

    #[test]
    fn a_backup_over_the_cap_is_not_kept_and_the_older_ones_stay() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path())
            .unwrap()
            .with_delete_backups(DeleteBackups {
                keep_days: 7,
                max: 0,
                max_mb: 1,
            });
        let older = create_and_delete(&server, 0);

        // Text that does not compress below the cap.
        let big: String = (0..80_000u64)
            .map(|i| format!("{:016x}\n", i.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
            .collect();
        let p = json!({"project": "org.grande", "files": [{"path": "a.txt", "content": big}]});
        assert_eq!(call(&server, "cg", "project_create", p)["ok"], true);
        let p = json!({"project": "org.grande", "confirm": "org.grande"});
        let deleted = call(&server, "dg", "project_delete", p)["result"].clone();
        assert_eq!(deleted["deleted"], true, "{deleted}");
        assert_eq!(deleted["backup"], Value::Null, "{deleted}");
        assert_eq!(deleted["backup_skipped"], "over_cap", "{deleted}");
        assert!(older.is_dir());

        let all = call(&server, "u1", "usage", json!({}))["result"].clone();
        let list = all["delete_backups"].as_array().unwrap();
        assert_eq!(list.len(), 1, "{all}");
        assert_eq!(list[0]["project"], "demo");
        assert!(list[0]["bytes"].as_u64().unwrap() > 0);
        assert_eq!(
            list[0]["expires_ms"].as_u64().unwrap() - list[0]["created_ms"].as_u64().unwrap(),
            7 * 24 * 3600 * 1000
        );

        // A deleted name still answers; a prefix that leaves nothing does not list it.
        let one = call(&server, "u2", "usage", json!({"project": "demo"}))["result"].clone();
        assert_eq!(one["delete_backups"].as_array().unwrap().len(), 1, "{one}");
        let none = call(&server, "u3", "usage", json!({"prefix": "org."}))["result"].clone();
        assert_eq!(none["delete_backups"], json!([]));
        let folder = call(&server, "u4", "usage", json!({"folder": "demo-01"}));
        assert_eq!(folder["ok"], false, "{folder}");
    }

    #[test]
    fn without_an_age_limit_a_backup_never_expires() {
        let limits = DeleteBackups {
            keep_days: 0,
            max: 0,
            max_mb: 0,
        };
        assert_eq!(limits.expires_ms(1), None);
        assert!(!limits.over_cap(u64::MAX));
    }

    #[test]
    fn delete_backups_are_bounded_by_number_age_and_size() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let limits = DeleteBackups {
            keep_days: 7,
            max: 2,
            max_mb: 0,
        };
        let server = Server::open(home.path(), work.path())
            .unwrap()
            .with_delete_backups(limits);
        let made: Vec<PathBuf> = (0..3).map(|i| create_and_delete(&server, i)).collect();
        assert!(!made[0].exists() && made[1].is_dir() && made[2].is_dir());

        let week_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        let dir = std::fs::File::open(&made[1]).unwrap();
        dir.set_modified(week_ago).unwrap();
        assert_eq!(limits.prune(home.path()), 1);
        assert!(!made[1].exists() && made[2].is_dir());

        // Over the size on its own, the newest stays and the older ones go.
        let last = create_and_delete(&server, 3);
        std::fs::write(last.join("relleno"), vec![0u8; 2 << 20]).unwrap();
        let tight = DeleteBackups {
            keep_days: 0,
            max: 0,
            max_mb: 1,
        };
        assert_eq!(tight.prune(home.path()), 1);
        assert!(last.is_dir() && !made[2].exists());
    }
}

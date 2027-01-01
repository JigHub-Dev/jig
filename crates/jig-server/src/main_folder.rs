//! The main folder: the person's own folder, where the project was made or cloned. jig keeps it up
//! to date while it holds nothing of its own, and never deletes, moves or empties it, nor writes
//! over a file whose content it does not hold.

// lang:file

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use jig_core::review::effective_scan;
use jig_fs::{WriteOptions, write_atomic};
use jig_scan::{StatCache, scan};
use jig_types::{
    Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath, TxId, msg, tr,
};
use ring::rand::SecureRandom;
use serde_json::{Value, json};

use crate::card::{FOLLOW_REASON, FolderCard, FolderState};
use crate::config::ProjectConfig;
use crate::landfilter::{BUILD_DIRS, ImportScreen, arriving_scan};
use crate::project::{FolderCtx, Project};
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// How long the trunk is left to move before the main folders are looked at.
const SETTLE: Duration = Duration::from_secs(3);
/// How many paths an answer names.
const NAMED: usize = 20;
/// Lists, in `.jig/`, what the folder holds that does not belong in the trunk.
const LOCAL_IGNORE: &str = "local-ignore";

/// The id of the main folder of project `name`: slot 0, which `start` never hands out.
pub(crate) fn main_id(name: &str) -> String {
    format!("{name}-00")
}

pub(crate) fn not_released() -> JigError {
    JigError::invalid(msg!(es: "la carpeta principal no se suelta; jig main --forget la separa de jig sin borrar nada", en: "the main folder is not released; jig main --forget detaches it from jig without deleting anything").get())
        .with_details(json!({"reason": "main_folder"}))
}

/// The scan of the main folder without the empty directories the person has and `base` does not:
/// they are theirs and stay on disk, but are no change. `None` when there is none.
pub(crate) fn without_own_empty_dirs(base: &Manifest, scanned: &Manifest) -> Option<Manifest> {
    let is_dir = |m: &Manifest, p: &RelPath| m.get(p).is_some_and(|e| e.kind == EntryKind::Dir);
    let own: Vec<RelPath> = (scanned.entries.iter())
        .filter(|(p, e)| e.kind == EntryKind::Dir && !is_dir(base, p))
        .map(|(p, _)| p.clone())
        .collect();
    if own.is_empty() {
        return None;
    }
    let mut kept = scanned.clone();
    for path in &own {
        kept.entries.remove(path);
    }
    // An empty directory of the trunk that now holds only these is still there.
    for path in &own {
        let mut above = path.parent();
        while let Some(dir) = above {
            let inside = format!("{}/", dir.as_str());
            if (kept.entries.keys()).any(|p| p.as_str().starts_with(&inside)) {
                break;
            }
            if let Some(entry) = base.get(&dir).filter(|_| is_dir(base, &dir)) {
                kept.entries.insert(dir, *entry);
                break;
            }
            above = dir.parent();
        }
    }
    Some(kept)
}

/// What `sync` and `status` say of the paths a directory of the person keeps out.
pub(crate) fn blocked_notice(paths: &[&str]) -> String {
    let shown = paths
        .iter()
        .take(NAMED)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    tr!(es: "falta del tronco: {shown}. En su sitio hay una carpeta con contenido (lo que jig ignora también cuenta) y jig no la toca; muévela o vacíala y jig sync lo escribe", en: "missing from the trunk: {shown}. A directory with something in it is in the way (what jig ignores counts too) and jig leaves it alone; move or empty it and jig sync writes it")
}

/// Whether `dir` carries the marker of the main folder `card`.
fn is_at(card: &FolderCard, dir: &Path) -> bool {
    let Some(marker) = marker(dir) else {
        return false;
    };
    marker["folder"].as_str() == Some(card.id.as_str())
        && card.main_token.is_some()
        && marker["main_token"].as_str() == card.main_token.as_deref()
}

fn marker(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(dir.join(".jig").join("folder.json")).ok()?).ok()
}

fn real(path: &Path) -> PathBuf {
    if let Ok(real) = jig_fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => real(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// Wakes the thread that keeps the main folders up to date; asleep it costs nothing.
#[derive(Debug, Default)]
pub(crate) struct Follower {
    state: Mutex<Due>,
    wake: Condvar,
}

#[derive(Debug, Default)]
struct Due {
    projects: BTreeSet<String>,
    stop: bool,
}

/// What a trunk tells when it moves; empty for those without a main folder to tell.
pub(crate) type FollowHook = Arc<std::sync::OnceLock<(Arc<Follower>, String)>>;

pub(crate) fn moved(hook: &FollowHook) {
    if let Some((follower, project)) = hook.get() {
        follower.nudge(project);
    }
}

impl Follower {
    pub(crate) fn nudge(&self, project: &str) {
        lock(&self.state).projects.insert(project.to_string());
        self.wake.notify_all();
    }

    pub(crate) fn stop(&self) {
        lock(&self.state).stop = true;
        self.wake.notify_all();
    }

    pub(crate) fn start(self: &Arc<Self>, server: Weak<Server>) {
        let follower = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("jig-follow".into())
            .spawn(move || follower.run(&server));
    }

    fn run(&self, server: &Weak<Server>) {
        while let Some(due) = self.next() {
            let Some(server) = server.upgrade() else {
                return;
            };
            // Each notice is served once: what cannot be done now waits for the next one.
            for name in due {
                server.follow_main(&name);
            }
        }
    }

    /// The projects to look at, once their trunks have settled; `None` when the server stops.
    fn next(&self) -> Option<BTreeSet<String>> {
        let mut state = lock(&self.state);
        while state.projects.is_empty() && !state.stop {
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        let until = Instant::now() + SETTLE;
        while !state.stop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Some(std::mem::take(&mut state.projects));
            }
            state = (self.wake.wait_timeout(state, left))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        None
    }
}

impl Project {
    /// The card of the main folder, if the project has one.
    pub(crate) fn main_card(&self) -> Result<Option<FolderCard>> {
        match FolderCard::load(&self.cards_dir(), &main_id(&self.name)) {
            Ok(card) => Ok(card.main.then_some(card)),
            Err(e) if e.code == ErrorCode::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Brings the main folder to the tip, if it follows and holds nothing of its own.
    fn follow_main_folder(&self) -> Result<()> {
        let Some(card) = self.main_card()? else {
            return Ok(());
        };
        if !card.follow
            || card.state != FolderState::Busy
            || card.base_tx >= self.store.tip().0
            || !is_at(&card, Path::new(&card.path))
        {
            return Ok(());
        }
        self.try_with_folder(&card.id, |ctx| ctx.follow_tip())
            .unwrap_or_else(|| {
                Err(crate::util::busy(
                    msg!(es: "la carpeta principal está ocupada", en: "the main folder is busy")
                        .get(),
                ))
            })
    }

    /// Takes jig out of the main folder `card`, without touching a file of the person: what the
    /// kit put, then `.jig/`. Nothing at all if the folder is not the one the card knows.
    pub(crate) fn leave_main_folder(
        &self,
        card: FolderCard,
        cfg: &ProjectConfig,
        tip: &Manifest,
    ) -> Result<()> {
        let dir = PathBuf::from(&card.path);
        self.with_card(card, |ctx| {
            if !is_at(&ctx.card, &dir) {
                return Ok(());
            }
            ctx.uninstall_kit(cfg, tip)?;
            ctx.forget_scan();
            let jig = dir.join(".jig");
            if std::fs::symlink_metadata(&jig).is_ok_and(|m| m.is_dir()) {
                std::fs::remove_dir_all(&jig)?;
            }
            Ok(())
        })
    }
}

impl FolderCtx<'_> {
    /// Refuses to read or write the main folder where jig left it when what is there is not it
    /// (moved, deleted, or another directory in its place).
    pub(crate) fn ensure_main_there(&self) -> Result<()> {
        if !self.card.main
            || self.card.state != FolderState::Busy
            || is_at(&self.card, &self.path())
        {
            return Ok(());
        }
        let (path, project) = (&self.card.path, &self.card.project);
        Err(JigError::new(
            ErrorCode::Conflict,
            tr!(es: "la carpeta principal de {project} ya no está en {path}: jig --project {project} main <carpeta> dice dónde está ahora", en: "the main folder of {project} is no longer at {path}: jig --project {project} main <folder> says where it is now"),
        )
        .with_details(json!({"reason": "main_gone", "path": path})))
    }

    /// The `sync` a person would run, for a folder with nothing of its own.
    fn follow_tip(&mut self) -> Result<()> {
        if !self.card.follow
            || self.card.pending.is_some()
            || !self.card.marked.is_empty()
            || !self.queue()?.is_empty()
            || self.read_pending()?.is_some()
        {
            return Ok(());
        }
        let first = self.card.next_photo;
        let photo = self.photo(FOLLOW_REASON)?;
        if !jig_core::draft(&self.base()?, &photo.manifest).is_empty() {
            return Ok(());
        }
        let done = self.sync_inner(FOLLOW_REASON).map(drop);
        // What this took counts against its own limit, never the person's photos.
        for photo in self.card.photos.iter_mut().filter(|p| p.id.0 >= first) {
            photo.reason = FOLLOW_REASON.into();
        }
        self.card.prune_photos(now_ms());
        self.save()?;
        done
    }

    /// Makes an empty folder the main one: the tip is written into it.
    fn fill(&mut self) -> Result<()> {
        let (tip, tip_manifest, cfg) = self.p.tip_state()?;
        let dir = self.path();
        std::fs::create_dir_all(&dir)?;
        self.card.state = FolderState::Busy;
        self.card.follow = true;
        self.write_env_files(&cfg)?;
        self.save()?;
        exclude_in_git(&dir);
        self.rebase_apply(&Manifest::new(), &tip_manifest, &tip_manifest, tip)?;
        self.install_kit(&cfg, &tip_manifest);
        exclude_in_git(&dir);
        self.save()
    }

    /// Makes a folder that holds files the main one, without changing any of them: finds what each
    /// is based on. Returns what stays only on this machine.
    fn take_over(&mut self, widens: bool) -> Result<Vec<String>> {
        let (tip, tip_manifest, cfg) = self.p.tip_state()?;
        let dir = self.path();
        std::fs::create_dir_all(dir.join(".jig"))?;
        let local = self.write_local_ignore(&dir, &cfg, &tip_manifest, widens)?;
        // What the trunk has and the folder's rules ignore is still the folder's to show.
        self.set_base(&tip_manifest, tip)?;
        self.forget_scan();
        let photo = self.photo("main")?;
        let (at, mut base) = closest_base(self.p, tip, &photo.manifest)?;
        (base.entries).retain(|path, _| tip_manifest.get(path).is_some() || !covered(&local, path));
        self.set_base(&base, at)?;
        self.card.state = FolderState::Busy;
        self.card.follow = true;
        self.write_env_files(&cfg)?;
        self.save()?;
        self.install_kit(&cfg, &tip_manifest);
        exclude_in_git(&dir);
        Ok(local)
    }

    /// Lists in `.jig/local-ignore` what `land` would not admit and the trunk does not have:
    /// dependency directories, compiled or oversized files and blocked secrets.
    fn write_local_ignore(
        &self,
        dir: &Path,
        cfg: &ProjectConfig,
        tip: &Manifest,
        widens: bool,
    ) -> Result<Vec<String>> {
        let list = dir.join(".jig").join(LOCAL_IGNORE);
        let write = |lines: &[String]| -> Result<()> {
            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            write_atomic(&list, text.as_bytes(), WriteOptions::default())?;
            Ok(())
        };
        let _ = std::fs::remove_file(&list);
        // The dependency directories first: reading them would fill the store.
        let mut local = build_dirs(dir, tip)?;
        write(&local)?;
        let store = &self.p.store;
        let mut cache = StatCache::new();
        cache.set_lets_secrets(true);
        cache.set_entry_limit(Some(self.p.tree_caps.per_commit));
        let found = scan(dir, store, &mut cache)?.manifest;
        let mut screen = ImportScreen::new(&cfg.land, widens);
        screen.arriving = Some(arriving_scan(Some(cfg)));
        let mut admitted = found.clone();
        let paths: Vec<RelPath> = found.entries.keys().cloned().collect();
        screen.sweep(store, &mut admitted, &paths)?;
        screen.sweep_names(&effective_scan(cfg.scan.as_ref()), &mut admitted);
        local.extend(
            (found.entries.keys())
                .filter(|p| admitted.get(p).is_none() && tip.get(p).is_none())
                .map(|p| p.as_str().to_string()),
        );
        write(&local)?;
        Ok(local)
    }
}

/// Whether the list `local` covers `path`.
fn covered(local: &[String], path: &RelPath) -> bool {
    let path = path.as_str();
    local.iter().any(|l| match l.strip_suffix('/') {
        Some(dir) => (path.strip_prefix(dir)).is_some_and(|r| r.starts_with('/')),
        None => l == path,
    })
}

/// The dependency directories below `dir` that nothing ignores and the trunk holds nothing of,
/// each with a trailing `/`.
fn build_dirs(dir: &Path, tip: &Manifest) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut todo = vec![String::new()];
    while let Some(rel) = todo.pop() {
        // A directory that cannot be read is the scan's to report.
        let Ok(entries) = std::fs::read_dir(dir.join(&rel)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !entry.file_type().is_ok_and(|t| t.is_dir())
                || jig_scan::is_builtin_ignored_name(&name)
            {
                continue;
            }
            let child = match rel.is_empty() {
                true => name.clone(),
                false => format!("{rel}/{name}"),
            };
            if BUILD_DIRS.contains(&name.as_str()) {
                found.push(child);
            } else {
                todo.push(child);
            }
        }
    }
    found.sort();
    // Asked about a file inside: a rule for directories says nothing of the bare name.
    let inside: Vec<RelPath> = (found.iter())
        .filter_map(|d| RelPath::new(&format!("{d}/_")).ok())
        .collect();
    let ignored = jig_scan::ignored_among(dir, &inside)?;
    Ok(found
        .into_iter()
        .filter(|d| {
            let below = format!("{d}/");
            !ignored.iter().any(|p| p.as_str() == format!("{d}/_"))
                && !tip.entries.keys().any(|p| p.as_str().starts_with(&below))
        })
        .map(|d| format!("{d}/"))
        .collect())
}

/// The base of each path of `folder`: what the trunk had there, if it ever had that very content,
/// and otherwise what the closest trunk change holds. Returns that change too. Refused where part of
/// the history is missing and it could be what tells an old file from unlanded work: taken for work,
/// its `land` would undo what others did since.
fn closest_base(project: &Project, tip: TxId, folder: &Manifest) -> Result<(TxId, Manifest)> {
    let mut missing = false;
    let same = |a: Option<&Entry>, b: Option<&Entry>| {
        a.map(|e| (e.kind, e.hash)) == b.map(|e| (e.kind, e.hash))
    };
    let mut before: Arc<Manifest> = Default::default();
    // Paths where the folder and the trunk at this change differ.
    let mut off = folder.entries.len() as i64;
    let mut best = (off, 0);
    let mut held: BTreeMap<RelPath, Entry> = BTreeMap::new();
    for id in 1..=tip.0 {
        // A copy of a server's trunk may not hold the earliest trees.
        let Ok(now) = project.store.manifest_at(TxId(id)) else {
            missing = true;
            continue;
        };
        for change in jig_core::diff(&before, &now) {
            let (old, new) = match change.op {
                ChangeOp::Add(new) => (None, Some(new)),
                ChangeOp::Modify { from, to } => (Some(from), Some(to)),
                ChangeOp::Delete(old) => (Some(old), None),
            };
            let mine = folder.get(&change.path);
            off += i64::from(!same(new.as_ref(), mine)) - i64::from(!same(old.as_ref(), mine));
            if let Some(new) = new
                && same(Some(&new), mine)
            {
                held.insert(change.path, new);
            }
        }
        if off <= best.0 {
            best = (off, id);
        }
        before = now;
    }
    let mut base = match best.1 {
        0 => Manifest::new(),
        id => (*project.store.manifest_at(TxId(id))?).clone(),
    };
    base.entries.extend(held);
    // An empty directory the older base lacks is no work that could be undone.
    let work = |c: &Change| !matches!(&c.op, ChangeOp::Add(new) if new.kind == EntryKind::Dir);
    if missing && jig_core::draft(&base, folder).iter().any(work) {
        return Err(JigError::new(
            ErrorCode::Conflict,
            msg!(es: "esta máquina no tiene toda la historia del proyecto, y sin ella no se distingue un archivo viejo de un cambio tuyo: baja la historia y repite", en: "this machine does not have the whole history of the project, and without it an old file cannot be told from a change of yours: get the history and try again").get(),
        )
        .with_details(json!({"reason": "history_missing"}))
        .with_next("jig history get"));
    }
    Ok((TxId(best.1), base))
}

/// Keeps jig's files out of the Git repository the folder may be, without touching `.gitignore`.
fn exclude_in_git(dir: &Path) {
    let git = dir.join(".git");
    if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let file = git.join("info").join("exclude");
    let mut text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return,
    };
    let kit =
        std::fs::read_to_string(dir.join(".jig").join("generated-ignore")).unwrap_or_default();
    let mut added = false;
    for wanted in std::iter::once(".jig/").chain(kit.lines().filter(|l| !l.is_empty())) {
        let line = format!("/{wanted}");
        if !text.lines().any(|l| l == line) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&line);
            text.push('\n');
            added = true;
        }
    }
    if added && std::fs::create_dir_all(git.join("info")).is_ok() {
        let _ = write_atomic(&file, text.as_bytes(), WriteOptions::default());
    }
}

/// Whether `dir` holds nothing of anyone's.
fn is_empty(dir: &Path) -> Result<bool> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let name = entry?.file_name();
        if !matches!(name.to_str(), Some(".DS_Store" | ".git" | ".jig")) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn new_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| {
            JigError::new(
                ErrorCode::Internal,
                msg!(es: "no se pudo generar la marca de la carpeta", en: "the folder's token could not be generated").get(),
            )
        })?;
    Ok(Hash::of(&bytes).to_hex())
}

impl Server {
    /// `main_folder`: what the main folder of a project is, or makes one (`dir`), sets whether it
    /// follows the trunk (`follow`) or detaches it (`forget`).
    pub(crate) fn main_folder(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        if project.trunk() != jig_types::trunk::PRINCIPAL {
            return Err(JigError::invalid(msg!(es: "la carpeta principal es del tronco principal", en: "the main folder belongs to the principal trunk").get()));
        }
        let dir = args.opt_str("dir")?;
        let follow = args.0.get("follow").and_then(Value::as_bool);
        let forget = args.flag("forget");
        if usize::from(dir.is_some()) + usize::from(follow.is_some()) + usize::from(forget) > 1 {
            return Err(JigError::invalid(msg!(es: "main_folder toma solo uno de `dir`, `follow` y `forget`", en: "main_folder takes only one of `dir`, `follow` and `forget`").get()));
        }
        if let Some(dir) = dir {
            return self.adopt_main(&project, Path::new(dir));
        }
        let Some(card) = project.main_card()? else {
            return Ok(json!({"main": null}));
        };
        if forget {
            return self.forget_main(&project, card);
        }
        if let Some(follow) = follow {
            let id = card.id.clone();
            project.with_card(card, |ctx| {
                ctx.card = FolderCard::load(&ctx.p.cards_dir(), &id)?;
                ctx.card.follow = follow;
                ctx.save()
            })?;
            if follow {
                self.follower.nudge(&project.name);
            }
        }
        Ok(json!({"main": main_view(&project)?}))
    }

    /// Looks at the main folder of `name` after its trunk moved.
    pub(crate) fn follow_main(&self, name: &str) {
        let Ok(project) = self.project(name) else {
            return;
        };
        if project.is_retired() || self.draining() {
            return;
        }
        if let Err(e) = project.follow_main_folder() {
            self.log_event(
                json!({"event": "main_folder_not_followed", "project": name, "code": e.code}),
            );
        }
    }

    /// Refuses the places that cannot be a main folder.
    fn check_main_place(&self, project: &Project, dir: &Path) -> Result<()> {
        let refuse = |why: &str| {
            Err(JigError::invalid(tr!(es: "{} no puede ser la carpeta principal: {why}", en: "{} cannot be the main folder: {why}", dir.display()))
                .server_path(dir)
                .with_details(json!({"reason": "main_place"})))
        };
        let home_dir = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let person = home_dir.map(|h| real(Path::new(&h)));
        if dir.parent().is_none() || person.as_deref().is_some_and(|h| h.starts_with(dir)) {
            return refuse(
                msg!(es: "es la raíz del disco o tu carpeta personal", en: "it is the root of the disk or your home directory").get(),
            );
        }
        let mut own = vec![real(self.home()), real(&project.work_default)];
        own.extend(person.map(|h| h.join(".jig")));
        if own.iter().any(|o| dir.starts_with(o) || o.starts_with(dir))
            || dir.join(".jig").join("projects").exists()
            || std::fs::symlink_metadata(dir.join(".jig")).is_ok_and(|m| !m.is_dir())
        {
            return refuse(
                msg!(es: "se cruza con las carpetas de jig", en: "it overlaps jig's own directories").get(),
            );
        }
        let id = main_id(&project.name);
        for at in dir.ancestors() {
            let Some(marker) = marker(at) else {
                continue;
            };
            // Its own marker, left by this very main folder before.
            let home = marker["home"].as_str().map(|h| real(Path::new(h)));
            if at != dir
                || marker["folder"].as_str() != Some(id.as_str())
                || home.is_some_and(|h| h != real(self.home()))
            {
                return refuse(
                    msg!(es: "está dentro de otra carpeta de jig", en: "it is inside another jig folder").get(),
                );
            }
        }
        for name in self.project_names() {
            let Ok(other) = self.project(&name) else {
                continue;
            };
            for card in other.list_cards()? {
                let path = real(Path::new(&card.path));
                if card.id != id && path.starts_with(dir) && path.exists() {
                    return refuse(
                        msg!(es: "contiene otra carpeta de jig", en: "it holds another jig folder")
                            .get(),
                    );
                }
            }
        }
        Ok(())
    }

    fn adopt_main(&self, project: &Arc<Project>, dir: &Path) -> Result<Value> {
        if !dir.is_absolute() {
            return Err(JigError::invalid(msg!(es: "`dir` tiene que ser una ruta absoluta", en: "`dir` must be an absolute path").get()));
        }
        let dir = real(dir);
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| !m.is_dir()) {
            return Err(JigError::invalid(
                tr!(es: "{} no es una carpeta", en: "{} is not a folder", dir.display()),
            )
            .server_path(&dir));
        }
        self.check_main_place(project, &dir)?;
        let id = main_id(&project.name);
        let token = new_token()?;
        let (card, before) = {
            let _family = lock(&project.family.alloc);
            let _alloc = lock(&project.alloc);
            if project.is_retired() {
                return Err(JigError::not_found(
                    tr!(es: "el proyecto {} no existe", en: "project {} does not exist", project.name),
                ));
            }
            let before = project.main_card()?;
            if let Some(card) = &before {
                if card.state == FolderState::Creating {
                    return Err(crate::util::busy(msg!(es: "la carpeta principal se está preparando", en: "the main folder is being set up").get()));
                }
                let old = PathBuf::from(&card.path);
                if is_at(card, &old) {
                    if real(&old) == dir {
                        return adopted(project, false, false, &[]);
                    }
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "{} ya tiene carpeta principal en {}: jig main --forget la separa antes de elegir otra", en: "{} already has its main folder at {}: jig main --forget detaches it before choosing another", project.name, card.path),
                    )
                    .server_path(&old)
                    .with_details(json!({"reason": "main_exists", "path": card.path})));
                }
                // Moved: the same folder, found by its token.
                if is_at(card, &dir) {
                    self.move_main(project, &card.id, &dir)?;
                    return adopted(project, false, false, &[]);
                }
            }
            let mut card = match &before {
                Some(card) => card.clone(),
                None => FolderCard {
                    id: id.clone(),
                    project: project.base_name().to_string(),
                    path: String::new(),
                    state: FolderState::Creating,
                    task: Some(msg!(es: "carpeta principal", en: "main folder").es.into()),
                    agent: None,
                    model: None,
                    human: None,
                    responsible: None,
                    graft: None,
                    agent_explicit: false,
                    base: project.store.put_manifest(&Manifest::new())?,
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
                    main: true,
                    follow: false,
                    main_token: None,
                },
            };
            // What the photos of a folder that is gone hold stays.
            card.path = dir.to_string_lossy().into_owned();
            card.state = FolderState::Creating;
            card.follow = false;
            card.main_token = Some(token);
            card.base = project.store.put_manifest(&Manifest::new())?;
            card.base_tx = 0;
            card.landed_tx = 0;
            card.queued.clear();
            card.marked.clear();
            card.pending = None;
            card.graft = None;
            project.store.sync_blobs()?;
            card.save(&project.cards_dir())?;
            (card, before)
        };
        let filled = is_empty(&dir)?;
        let had_jig = dir.join(".jig").exists();
        let widens = self.widens_filter();
        let done = project.with_folder(&card.id, |ctx| {
            ctx.forget_scan();
            match filled {
                true => ctx.fill().map(|()| Vec::new()),
                false => ctx.take_over(widens),
            }
        });
        match done {
            Ok(local) => adopted(project, true, filled, &local),
            Err(e) => {
                // A half filled folder keeps its card: the write is finished later.
                let filling = filled
                    && FolderCard::load(&project.cards_dir(), &card.id)
                        .is_ok_and(|c| c.state == FolderState::Busy);
                if !filling {
                    if !had_jig {
                        let _ = std::fs::remove_dir_all(dir.join(".jig"));
                    } else {
                        let _ = std::fs::remove_file(dir.join(".jig").join(LOCAL_IGNORE));
                    }
                    let _ = match before {
                        Some(old) => old.save(&project.cards_dir()),
                        None => std::fs::remove_file(
                            project.cards_dir().join(format!("{}.json", card.id)),
                        )
                        .map_err(Into::into),
                    };
                }
                Err(e)
            }
        }
    }

    /// Records that the main folder is now at `dir`.
    fn move_main(&self, project: &Project, id: &str, dir: &Path) -> Result<()> {
        let mut card = FolderCard::load(&project.cards_dir(), id)?;
        card.path = dir.to_string_lossy().into_owned();
        let cfg = project.tip_config()?;
        project.with_card(card, |ctx| {
            ctx.forget_scan();
            ctx.save()?;
            ctx.write_env_files(&cfg)
        })
    }

    /// For a request whose marker is at `root` and not where the card of the main folder says:
    /// `true` once the card follows a folder that was moved; `false` for a copy.
    pub(crate) fn main_moved(
        &self,
        project: &Project,
        card: &FolderCard,
        root: &Path,
    ) -> Result<bool> {
        let dir = real(root);
        if !card.main || !is_at(card, &dir) {
            return Ok(false);
        }
        if is_at(card, Path::new(&card.path)) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} es una copia: la carpeta principal de {} es {}", en: "{} is a copy: the main folder of {} is {}", dir.display(), card.project, card.path),
            )
            .server_path(&dir)
            .with_details(json!({"reason": "main_copy", "path": card.path})));
        }
        self.check_main_place(project, &dir)?;
        self.move_main(project, &card.id, &dir)?;
        Ok(true)
    }

    fn forget_main(&self, project: &Project, card: FolderCard) -> Result<Value> {
        let path = PathBuf::from(&card.path);
        let (_, tip, cfg) = project.tip_state()?;
        let waiting = || {
            Err(JigError::new(
                ErrorCode::Conflict,
                msg!(es: "hay lands sin enviar en la carpeta principal: espera a que entren (jig status) antes de separarla", en: "there are unsent lands in the main folder: wait for them to land (jig status) before detaching it").get(),
            )
            .with_details(json!({"reason": "queued"})))
        };
        let remove = |id: &str| -> Result<()> {
            let _ = std::fs::remove_file(project.cache_dir().join(format!("{id}.json")));
            let _ = std::fs::remove_file(project.cards_dir().join(format!("{id}.rename")));
            std::fs::remove_file(project.cards_dir().join(format!("{id}.json")))?;
            Ok(())
        };
        let id = card.id.clone();
        if is_at(&card, &path) {
            project.with_folder(&id, |ctx| {
                if !ctx.queue()?.is_empty() || ctx.read_pending()?.is_some() {
                    return waiting();
                }
                Ok(())
            })?;
            project.leave_main_folder(card, &cfg, &tip)?;
        }
        remove(&id)?;
        Ok(json!({"main": null, "forgotten": path}))
    }
}

/// The main folder as `main_folder` answers it.
fn main_view(project: &Project) -> Result<Value> {
    let Some(card) = project.main_card()? else {
        return Ok(Value::Null);
    };
    let (tip, tip_manifest) = project.store.tip_manifest_shared()?;
    let base = project.store.manifest_shared(&card.base)?;
    Ok(json!({
        "folder": card.id,
        "path": card.path,
        "exists": is_at(&card, Path::new(&card.path)),
        "base_tx": card.base_tx,
        "tip": tip.0,
        "behind": match card.base_tx < tip.0 {
            true => jig_core::diff(&base, &tip_manifest).len(),
            false => 0,
        },
        "draft": project.card_draft(&card)?.len(),
        "follow": card.follow,
    }))
}

/// The answer of `main_folder` with `dir`.
fn adopted(project: &Project, adopted: bool, filled: bool, local: &[String]) -> Result<Value> {
    let draft = match project.main_card()? {
        Some(card) => project.card_draft(&card)?,
        None => Vec::new(),
    };
    Ok(json!({
        "main": main_view(project)?,
        "adopted": adopted,
        "filled": filled,
        "local_only": {
            "count": local.len(),
            "paths": local.iter().take(NAMED).collect::<Vec<_>>(),
        },
        "draft_paths": draft.iter().take(NAMED).map(|c| c.path.as_str()).collect::<Vec<_>>(),
    }))
}

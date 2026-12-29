//! Automatic photos of the work folders: a few seconds after a folder stops changing, `jigd` keeps
//! a photo of it (reason `auto`). The folders are watched (FSEvents, inotify) and the one thread here
//! sleeps until something changes. A watcher may go mute and say nothing of it: every few minutes a
//! file of jig's own is written in the folder, and one that does not tell of it is opened again. Some
//! changes no watcher tells (a file still open, one written through `mmap` or by another name): a
//! folder where something was done is looked at whole every hour. Nothing kept leaves the machine.
//!
//! A photo is never taken while the folder is held by an operation (`sync`, `resolve`, `land`): the
//! folder's lock is only tried. The automatic photos have their own limits (count, age and space)
//! and never push out a photo an order took.

// lang:file

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(not(target_os = "linux"))]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{ErrorCode, Hash, Manifest, PhotoId, RelPath, msg};
use notify::event::{AccessKind, AccessMode, CreateKind, MetadataKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;

use crate::card::{AUTO_REASON, FolderState, PhotoRecord};
use crate::hooks::AutoPhotographer;
use crate::project::{FolderCtx, Project};
use crate::server::Server;
use crate::util::{Result, lock, now_ms};

/// The key of the user's `config` file (`jig config auto-photos`).
const SETTING: &str = "auto_photos";
/// The most paths of one folder remembered between two photos; with more, the folder is just
/// scanned.
const PATHS_KEPT: usize = 512;
/// A write that goes on is waited for at most this many times the longest gap between photos.
const LONG_WRITE: u32 = 10;
/// How long after its last automatic photo what the server remembers of a folder's scan is let go.
const RELEASE_AFTER: Duration = Duration::from_secs(60);
/// Written and removed in a folder to see whether its watcher tells. Inside `.jig`: no scan sees it.
const SIGNAL: &str = ".jig/watched";
/// A watcher that has not told of [`SIGNAL`] after this long is mute.
const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
/// A folder whose watcher has not opened after this long starts to be looked at from time to time.
const OPENS_WITHIN: Duration = Duration::from_secs(2);
/// How many times at most the directories of a folder are read to watch them.
#[cfg(target_os = "linux")]
const DIRS_ROUNDS: usize = 5;
/// The soonest two looks at the set of watched folders happen.
const RESYNC_EVERY: Duration = Duration::from_secs(1);
/// How long until a folder is tried again when the disk was full.
const FULL_RETRY: Duration = Duration::from_secs(60);
/// The automatic photos of a folder take at most 2 % of one core: after one that cost X of CPU,
/// the next is not taken before 50 times X.
const SPACING: u32 = 50;

/// ... but it is never waited for longer than this: what is measured is what the whole server used
/// meanwhile, and a folder with changes is not left for long without a photo.
const MOST_SPACING: Duration = Duration::from_secs(5 * 60);

/// How long after a photo that cost `cost` of CPU the next one may be taken.
fn spacing(cost: Duration, least: Duration) -> Duration {
    least.max(cost.saturating_mul(SPACING).min(MOST_SPACING))
}

/// The CPU used since `started`, when `cpu` had been used. It counts the whole process, so what
/// runs beside a photo only spaces them further. Where it cannot be asked, every core for all the
/// time that went by.
fn cost_since(started: Instant, cpu: Option<Duration>) -> Duration {
    match (cpu, jig_fs::process_cpu_time()) {
        (Some(before), Some(now)) => now.saturating_sub(before),
        _ => {
            let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            (started.elapsed()).saturating_mul(u32::try_from(cores).unwrap_or(u32::MAX))
        }
    }
}

/// `[auto_photos]` of `jigd.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Tuning {
    /// Without changes for this long, a photo is taken.
    pub quiet_ms: u64,
    /// With changes that do not stop, one photo at most this often.
    pub max_gap_ms: u64,
    /// The soonest two automatic photos of a folder are taken.
    pub min_gap_ms: u64,
    /// The most automatic photos a folder keeps.
    pub keep: usize,
    /// For how many hours an automatic photo is kept.
    pub keep_h: u64,
    /// The most content the automatic photos of a folder add, in MiB.
    pub max_mb: u64,
    /// Below this much free space no automatic photo is taken, in MiB.
    pub min_free_mb: u64,
    /// The most inotify watches this server takes (Linux). Without it, half of the system's limit.
    pub max_watches: Option<usize>,
    /// How often a folder that cannot be watched is looked at.
    pub poll_ms: u64,
    /// How often the watcher of a folder is asked whether it still tells.
    pub check_ms: u64,
    /// How often, at most, a watched folder where something was done is looked at whole.
    pub whole_ms: u64,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            quiet_ms: 5_000,
            max_gap_ms: 60_000,
            min_gap_ms: 10_000,
            keep: crate::card::KEEP_AUTO,
            keep_h: 24,
            max_mb: 256,
            min_free_mb: 2048,
            max_watches: None,
            poll_ms: 60_000,
            check_ms: 300_000,
            whole_ms: 3_600_000,
        }
    }
}

/// Whether the person left automatic photos on (they are, unless `auto_photos = off`). The home of
/// a server's clones (`<home>/remotes/<server>`) follows the person's home when it says nothing.
fn enabled(home: &Path) -> bool {
    let said = |home: &Path| {
        let config = std::fs::read_to_string(home.join("config")).ok()?;
        config
            .lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == SETTING)
            .map(|(_, v)| v.trim() != "off")
    };
    said(home)
        .or_else(|| {
            let remotes = home.parent()?;
            (remotes.file_name()? == "remotes")
                .then(|| said(remotes.parent()?))
                .flatten()
        })
        .unwrap_or(true)
}

/// A path that changed: when it was first and last seen changing.
#[derive(Debug, Clone, Copy)]
struct Seen {
    first: Instant,
    last: Instant,
}

/// What changed in a folder since it was last looked at.
#[derive(Debug)]
struct Pending {
    first: Instant,
    last: Instant,
    paths: HashMap<String, Seen>,
    /// More happened than `paths` says (or what happened is not known): scan the folder.
    unknown: bool,
}

impl Pending {
    fn at(now: Instant) -> Pending {
        Pending {
            first: now,
            last: now,
            paths: HashMap::new(),
            unknown: false,
        }
    }

    /// Adds back what was taken for a photo that was not taken after all, so that the paths
    /// written since the last one stay whole.
    fn add(&mut self, taken: Pending) {
        self.first = self.first.min(taken.first);
        self.unknown |= taken.unknown;
        for (path, seen) in taken.paths {
            let room = self.paths.len() < PATHS_KEPT;
            match self.paths.get_mut(&path) {
                Some(held) => held.first = held.first.min(seen.first),
                None if room => {
                    self.paths.insert(path, seen);
                }
                None => self.unknown = true,
            }
        }
    }
}

/// The paths a photo may look at, together with their directories up to the root, or `None` when it
/// has to walk the whole folder: nothing says what changed, events were lost (`IN_Q_OVERFLOW`,
/// `MustScanSubDirs`) or more changed than is remembered.
fn named(taken: Option<&Pending>) -> Option<Vec<RelPath>> {
    let p = taken.filter(|p| !p.unknown)?;
    p.paths.keys().map(|k| RelPath::new(k).ok()).collect()
}

/// Takes the automatic photo, of the paths `named` or of the whole folder. Only here: `status`,
/// `diff` and `land` must never trust the watcher.
fn photograph(ctx: &mut FolderCtx<'_>, named: Option<&[RelPath]>) -> Result<PhotoId> {
    let photo = match named {
        Some(paths) => ctx.photo_of(AUTO_REASON, paths)?,
        None => ctx.photo(AUTO_REASON)?,
    };
    ctx.p.photographed(&ctx.card, &photo);
    Ok(photo.id)
}

/// A watched folder, as the watchers' threads see it.
#[derive(Debug)]
struct Root {
    path: PathBuf,
    pending: Mutex<Option<Pending>>,
    /// Whether the rules ignore each directory asked about.
    ignored_dirs: Mutex<HashMap<String, bool>>,
    /// A directory appeared, went or moved: the watches of the folder are made again.
    rewalk: AtomicBool,
    /// The watcher told of [`SIGNAL`] since it was last written.
    heard: AtomicBool,
}

impl Root {
    /// What was taken and not photographed is still to be photographed.
    fn put_back(&self, taken: Option<Pending>, now: Instant) {
        let mut pending = lock(&self.pending);
        let held = pending.get_or_insert_with(|| Pending::at(now));
        match taken {
            Some(taken) => held.add(taken),
            // A folder looked at from time to time: nothing says what changed in it.
            None => held.unknown = true,
        }
    }

    fn dir_ignored(&self, dir: &str) -> bool {
        if dir.is_empty() {
            return false;
        }
        if let Some(known) = lock(&self.ignored_dirs).get(dir) {
            return *known;
        }
        let ignored = ignored_dir(&self.path, dir);
        lock(&self.ignored_dirs).insert(dir.to_string(), ignored);
        ignored
    }
}

/// Whether the rules of the folder ignore the directory `dir`, asked as a scan would meet it: by
/// something inside it.
fn ignored_dir(root: &Path, dir: &str) -> bool {
    let Ok(inside) = RelPath::new(&format!("{dir}/jig-probe")) else {
        return false;
    };
    jig_scan::ignored_among(root, [&inside]).is_ok_and(|found| !found.is_empty())
}

#[derive(Debug, Default)]
struct Inbox {
    /// Something was added since the thread last looked.
    news: bool,
    /// The set of open folders may have changed.
    resync: bool,
    stop: bool,
}

#[derive(Debug, Default)]
struct Shared {
    inbox: Mutex<Inbox>,
    wake: Condvar,
    roots: RwLock<HashMap<PathBuf, Arc<Root>>>,
    watching: AtomicUsize,
    disk_full: AtomicBool,
    /// Contents of dropped photos still to be removed, by project.
    unswept: Mutex<HashMap<String, HashSet<Hash>>>,
}

impl Shared {
    fn tell(&self, f: impl FnOnce(&mut Inbox)) {
        let mut inbox = lock(&self.inbox);
        f(&mut inbox);
        inbox.news = true;
        self.wake.notify_all();
    }

    fn root_of(&self, path: &Path) -> Option<Arc<Root>> {
        let roots = self.roots.read().unwrap_or_else(|e| e.into_inner());
        path.ancestors().find_map(|p| roots.get(p).cloned())
    }

    /// Called by the watchers' threads.
    fn event(&self, event: notify::Result<Event>) {
        let Ok(event) = event else {
            return;
        };
        if event.need_rescan() {
            let roots: Vec<_> = (self.roots.read().unwrap_or_else(|e| e.into_inner()))
                .values()
                .cloned()
                .collect();
            for root in roots {
                root.rewalk.store(true, Ordering::SeqCst);
                self.note(&root, None);
            }
            return;
        }
        // Reading is not a change (and a photo reads): only what was written is.
        // What may be a new directory: it needs watches of its own (inotify).
        let made = match event.kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => false,
            EventKind::Access(_) => return,
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => return,
            EventKind::Create(CreateKind::Folder)
            | EventKind::Remove(RemoveKind::Folder)
            | EventKind::Modify(ModifyKind::Name(_)) => true,
            _ => false,
        };
        for path in &event.paths {
            let Some(root) = self.root_of(path) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(&root.path) else {
                continue;
            };
            let Some(rel) = rel.to_str() else {
                self.note(&root, None);
                continue;
            };
            if rel == SIGNAL {
                root.heard.store(true, Ordering::SeqCst);
                continue;
            }
            if rel.is_empty() || rel.split('/').any(jig_scan::is_builtin_ignored_name) {
                continue;
            }
            let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
            if root.dir_ignored(dir) {
                continue;
            }
            if jig_scan::RULE_FILES.contains(&name) {
                lock(&root.ignored_dirs).clear();
                root.rewalk.store(true, Ordering::SeqCst);
                // What the rules say of other files changed with it.
                self.note(&root, None);
            }
            if made && path.is_dir() {
                root.rewalk.store(true, Ordering::SeqCst);
            }
            self.note(&root, Some(rel));
        }
    }

    fn note(&self, root: &Root, rel: Option<&str>) {
        let now = Instant::now();
        let mut pending = lock(&root.pending);
        let fresh = pending.is_none();
        let p = pending.get_or_insert_with(|| Pending::at(now));
        p.last = now;
        let room = p.paths.len() < PATHS_KEPT;
        match rel {
            Some(rel) => match p.paths.get_mut(rel) {
                Some(seen) => seen.last = now,
                None if room => {
                    let seen = Seen {
                        first: now,
                        last: now,
                    };
                    p.paths.insert(rel.to_string(), seen);
                }
                None => p.unknown = true,
            },
            None => p.unknown = true,
        }
        drop(pending);
        // The thread sleeps until the folder is due: only news that change that wake it.
        if fresh {
            self.tell(|_| {});
        }
    }
}

/// The server's side of the automatic photos.
#[derive(Debug)]
pub(crate) struct AutoPhotos {
    shared: Arc<Shared>,
}

impl AutoPhotos {
    /// Starts the thread that watches the open folders and photographs them.
    pub(crate) fn start(server: &Arc<Server>, tuning: Tuning) -> AutoPhotos {
        let shared = Arc::new(Shared::default());
        shared.tell(|i| i.resync = true);
        let mut manager = Manager::new(Arc::downgrade(server), Arc::clone(&shared), tuning);
        let _ = std::thread::Builder::new()
            .name("jig-photos".into())
            .spawn(move || manager.run());
        AutoPhotos { shared }
    }
}

impl AutoPhotographer for AutoPhotos {
    fn resync(&self) {
        let mut inbox = lock(&self.shared.inbox);
        if !inbox.resync {
            inbox.resync = true;
            inbox.news = true;
            self.shared.wake.notify_all();
        }
    }

    fn stop(&self) {
        self.shared.tell(|i| i.stop = true);
    }

    fn watching(&self) -> usize {
        self.shared.watching.load(Ordering::SeqCst)
    }

    fn make_room(&self, trunks: &[Arc<Project>], short: u64) -> bool {
        let Some(first) = trunks.first() else {
            return false;
        };
        if !first.quota_bytes().is_ok_and(|q| q.is_some()) {
            return false;
        }
        // Every trunk of a project keeps its contents in the same store.
        let store = first.store.blobs().usage();
        let kept = lock(&self.shared.unswept).remove(first.base_name());
        let mut gone = kept.unwrap_or_default();
        gone.extend(drop_oldest(trunks, short));
        if gone.is_empty() {
            return false;
        }
        match first.sweep(&gone) {
            Ok(()) => first.store.blobs().usage().loose_bytes < store.loose_bytes,
            // Something else is using the project: swept the next time room is needed.
            Err(_) => {
                lock(&self.shared.unswept).insert(first.base_name().to_string(), gone);
                false
            }
        }
    }

    fn notice(&self) -> Option<&'static str> {
        self.shared.disk_full.load(Ordering::SeqCst).then(|| {
            msg!(es: "no se guardan fotos automáticas: el disco está casi lleno. Libera espacio (las fotos de tus órdenes se siguen guardando)", en: "no automatic snapshots are being taken: the disk is almost full. Free some space (the snapshots of your commands are still kept)").get()
        })
    }
}

/// How one folder is followed.
enum Watch {
    /// One FSEvents stream over the folder's tree.
    #[cfg(not(target_os = "linux"))]
    Tree(#[expect(dead_code, reason = "watches while it lives")] RecommendedWatcher),
    /// The directories of the folder watched with inotify.
    #[cfg(target_os = "linux")]
    Dirs(HashSet<PathBuf>),
    /// Its watcher is being opened, on a thread of its own: the system may take minutes. Meanwhile it
    /// is looked at from time to time.
    #[cfg(not(target_os = "linux"))]
    Opening(mpsc::Receiver<Opened>),
    /// It cannot be watched: it is looked at from time to time.
    Poll,
}

impl Watch {
    fn is_polled(&self) -> bool {
        match self {
            #[cfg(not(target_os = "linux"))]
            Watch::Opening(_) => true,
            Watch::Poll => true,
            _ => false,
        }
    }
}

#[cfg(not(target_os = "linux"))]
type Opened = std::result::Result<RecommendedWatcher, String>;

/// A watcher of the whole tree of `path`.
#[cfg(not(target_os = "linux"))]
fn open_tree(shared: Arc<Shared>, path: &Path) -> Opened {
    let mut watcher =
        notify::recommended_watcher(move |event| shared.event(event)).map_err(|e| e.to_string())?;
    watcher
        .watch(path, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;
    Ok(watcher)
}

struct Folder {
    project: Weak<Project>,
    id: String,
    root: Arc<Root>,
    watch: Watch,
    /// The next look of a polled folder.
    poll_at: Instant,
    /// Not tried before this.
    after: Instant,
    /// The CPU the last photo took.
    cost: Duration,
    /// When its watcher is asked again.
    ask_at: Instant,
    /// It was asked, and has until then to tell.
    answer_by: Option<Instant>,
    /// When it is looked at whole, if something was done in it since it last was.
    whole_at: Instant,
    /// Something was told of it since it was last looked at whole.
    active: bool,
    /// When its card was last written, then: every order of jig on the folder writes it.
    card: Option<SystemTime>,
    /// The next photo looks at the whole of it.
    whole: bool,
    /// The content each photo added, by photo number.
    added: HashMap<u64, u64>,
    release_at: Option<Instant>,
    /// The error already logged.
    said: Option<String>,
}

struct Manager {
    server: Weak<Server>,
    shared: Arc<Shared>,
    tuning: Tuning,
    folders: HashMap<PathBuf, Folder>,
    #[cfg(not(target_os = "linux"))]
    open: fn(Arc<Shared>, &Path) -> Opened,
    /// One inotify instance for every folder.
    #[cfg(target_os = "linux")]
    inotify: Option<RecommendedWatcher>,
    #[cfg(target_os = "linux")]
    watches: usize,
    resynced: Instant,
    resync_wanted: bool,
    /// No folder is looked at whole for want of news before this: they take turns.
    rested: Instant,
    /// How many times a folder was looked at whole.
    #[cfg(test)]
    wholes: usize,
    /// The folders that could not be watched were already logged.
    said_poll: HashSet<PathBuf>,
}

impl Manager {
    fn new(server: Weak<Server>, shared: Arc<Shared>, tuning: Tuning) -> Manager {
        Manager {
            server,
            shared,
            tuning,
            folders: HashMap::new(),
            #[cfg(not(target_os = "linux"))]
            open: open_tree,
            #[cfg(target_os = "linux")]
            inotify: None,
            #[cfg(target_os = "linux")]
            watches: 0,
            resynced: Instant::now() - RESYNC_EVERY,
            resync_wanted: false,
            rested: Instant::now(),
            #[cfg(test)]
            wholes: 0,
            said_poll: HashSet::new(),
        }
    }

    fn run(&mut self) {
        loop {
            let due = self.next_due();
            {
                let mut inbox = lock(&self.shared.inbox);
                if !inbox.news && !inbox.stop {
                    inbox = match due {
                        // Nothing to do until something changes: no timer at all.
                        None => (self.shared.wake.wait(inbox)).unwrap_or_else(|e| e.into_inner()),
                        Some(at) => {
                            let wait = at.saturating_duration_since(Instant::now());
                            let woken = self.shared.wake.wait_timeout(inbox, wait);
                            woken.unwrap_or_else(|e| e.into_inner()).0
                        }
                    };
                }
                if inbox.stop {
                    return;
                }
                inbox.news = false;
                self.resync_wanted |= std::mem::take(&mut inbox.resync);
            }
            let Some(server) = self.server.upgrade() else {
                return;
            };
            if self.resync_wanted && self.resynced.elapsed() >= RESYNC_EVERY {
                self.resync(&server);
            }
            #[cfg(not(target_os = "linux"))]
            self.take_opened();
            let now = Instant::now();
            let ready: Vec<PathBuf> = (self.folders.iter())
                .filter(|(_, f)| self.due(f).is_some_and(|at| at <= now))
                .map(|(path, _)| path.clone())
                .collect();
            for path in ready {
                if lock(&self.shared.inbox).stop {
                    return;
                }
                self.ask(&path);
                self.look(&server, &path);
            }
            self.release(now);
        }
    }

    /// When the thread has to wake by itself.
    fn next_due(&self) -> Option<Instant> {
        let folders = self.folders.values();
        let looks = folders.filter_map(|f| match (self.due(f), f.release_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        });
        let resync = self.resync_wanted.then(|| self.resynced + RESYNC_EVERY);
        looks.chain(resync).min()
    }

    fn due(&self, f: &Folder) -> Option<Instant> {
        if f.watch.is_polled() {
            return Some(f.poll_at.max(f.after));
        }
        let own = f.whole_at.min(f.answer_by.unwrap_or(f.ask_at));
        let next = self.told(f).map_or(own, |at| at.min(own));
        Some(next.max(f.after))
    }

    /// When what was told of a folder is to be photographed.
    fn told(&self, f: &Folder) -> Option<Instant> {
        let quiet = Duration::from_millis(self.tuning.quiet_ms);
        let max_gap = Duration::from_millis(self.tuning.max_gap_ms);
        let pending = lock(&f.root.pending);
        (pending.as_ref()).map(|p| (p.last + quiet).min(p.first + max_gap))
    }

    /// Asks the watcher of a folder, when it is time, whether it still tells. One that does not is
    /// opened again and the folder looked at whole.
    fn ask(&mut self, path: &Path) {
        let now = Instant::now();
        let every = Duration::from_millis(self.tuning.check_ms);
        let Some(folder) = self.folders.get_mut(path) else {
            return;
        };
        if folder.watch.is_polled() {
            return;
        }
        match folder.answer_by {
            Some(by) if now >= by => {
                folder.answer_by = None;
                if !folder.root.heard.load(Ordering::SeqCst) {
                    self.open_again(path);
                }
            }
            None if now >= folder.ask_at => {
                folder.ask_at = now + every;
                folder.root.heard.store(false, Ordering::SeqCst);
                let signal = path.join(SIGNAL);
                let sent = std::fs::write(&signal, []).and_then(|()| std::fs::remove_file(&signal));
                match sent {
                    Ok(()) => folder.answer_by = Some(now + every.min(ANSWERS_WITHIN)),
                    // Nothing says whether it tells.
                    Err(_) => folder.root.put_back(None, now),
                }
            }
            _ => {}
        }
    }

    /// Whether something was done in a folder since it was last looked at whole.
    fn worked_in(folder: &Folder) -> bool {
        let card = (folder.project.upgrade()).and_then(|project| card_time(&project, &folder.id));
        folder.active || lock(&folder.root.pending).is_some() || card != folder.card
    }

    /// Watches the folders that are open and forgets the others.
    fn resync(&mut self, server: &Arc<Server>) {
        self.resync_wanted = false;
        self.resynced = Instant::now();
        let mut open = HashMap::new();
        if enabled(&server.home) {
            for project in server.all_instances() {
                if project.retired.load(Ordering::SeqCst) {
                    continue;
                }
                for card in project.list_cards().unwrap_or_default() {
                    if card.state != FolderState::Busy || card.for_request_ms.is_some() {
                        continue;
                    }
                    if let Ok(path) = jig_fs::canonicalize(&card.path) {
                        open.insert(path, (Arc::downgrade(&project), card.id));
                    }
                }
            }
        }
        let gone: Vec<PathBuf> = (self.folders.iter())
            .filter(|(path, f)| open.get(*path).is_none_or(|(_, id)| *id != f.id))
            .map(|(path, _)| path.clone())
            .collect();
        for path in gone {
            self.forget(&path);
        }
        for (path, (project, id)) in open {
            if !self.folders.contains_key(&path) {
                self.follow(path, project, id);
            }
        }
        self.shared
            .watching
            .store(self.folders.len(), Ordering::SeqCst);
    }

    fn follow(&mut self, path: PathBuf, project: Weak<Project>, id: String) {
        // Looked at once: what changed while nobody watched is in no photo yet.
        let mut first = Pending::at(Instant::now());
        first.unknown = true;
        let root = Arc::new(Root {
            path: path.clone(),
            pending: Mutex::new(Some(first)),
            ignored_dirs: Mutex::default(),
            rewalk: AtomicBool::new(false),
            heard: AtomicBool::new(false),
        });
        (self.shared.roots.write().unwrap_or_else(|e| e.into_inner()))
            .insert(path.clone(), Arc::clone(&root));
        let now = Instant::now();
        let mut folder = Folder {
            project,
            id,
            root,
            watch: Watch::Poll,
            poll_at: now,
            after: now,
            cost: Duration::ZERO,
            ask_at: now + Duration::from_millis(self.tuning.check_ms),
            answer_by: None,
            whole_at: now + Duration::from_millis(self.tuning.whole_ms),
            active: false,
            card: None,
            whole: true,
            added: HashMap::new(),
            release_at: None,
            said: None,
        };
        // Windows drives seen from WSL report no change.
        let watched = match jig_fs::windows_mount(&path) {
            Some(_) => Err("drvfs".to_string()),
            None => self.watch(&folder, None),
        };
        match watched {
            Ok(watch) => {
                if watch.is_polled() {
                    folder.poll_at = now + OPENS_WITHIN;
                }
                folder.watch = watch;
            }
            Err(why) => self.say_polled(&path, &why),
        }
        self.folders.insert(path, folder);
    }

    fn say_polled(&mut self, path: &Path, why: &str) {
        if self.said_poll.insert(path.to_path_buf()) {
            eprintln!(
                "{}",
                jig_types::tr!(
                    es: "jig: fotos automáticas: no se puede vigilar {} ({why}): se revisa cada {} s",
                    en: "jig: automatic snapshots: {} cannot be watched ({why}): it is checked every {} s",
                    path.display(),
                    self.tuning.poll_ms / 1000,
                    why = why
                )
            );
        }
    }

    /// Opens the watcher of a folder, in place of `old` if it had one. On a thread: closing one
    /// waits for the system too.
    #[cfg(not(target_os = "linux"))]
    fn watch(&mut self, folder: &Folder, old: Option<Watch>) -> std::result::Result<Watch, String> {
        let (tell, opened) = mpsc::channel();
        let (open, shared) = (self.open, Arc::clone(&self.shared));
        let path = folder.root.path.clone();
        std::thread::Builder::new()
            .name("jig-watch".into())
            .spawn(move || {
                let watcher = open(Arc::clone(&shared), &path);
                // Nobody takes that of a folder released meanwhile.
                if tell.send(watcher).is_ok() {
                    shared.tell(|_| {});
                }
                drop(old);
            })
            .map_err(|e| e.to_string())?;
        Ok(Watch::Opening(opened))
    }

    /// Opens again the watcher of a folder: it went mute. What it did not tell is looked for once it
    /// is open, or meanwhile if that takes long.
    #[cfg(not(target_os = "linux"))]
    fn open_again(&mut self, path: &Path) {
        let Some(mut folder) = self.folders.remove(path) else {
            return;
        };
        let old = std::mem::replace(&mut folder.watch, Watch::Poll);
        folder.poll_at = Instant::now() + OPENS_WITHIN;
        match self.watch(&folder, Some(old)) {
            Ok(watch) => folder.watch = watch,
            Err(why) => self.say_polled(path, &why),
        }
        self.folders.insert(path.to_path_buf(), folder);
    }

    /// Opens again the watcher, which went mute: one serves every folder, so what it did not tell is
    /// looked for in all of them.
    #[cfg(target_os = "linux")]
    fn open_again(&mut self, _path: &Path) {
        self.inotify = None;
        self.watches = 0;
        let watched = |f: &Folder| matches!(f.watch, Watch::Dirs(_));
        let all: Vec<PathBuf> = (self.folders.iter())
            .filter(|(_, f)| watched(f))
            .map(|(path, _)| path.clone())
            .collect();
        for path in all {
            let Some(mut folder) = self.folders.remove(&path) else {
                continue;
            };
            let now = Instant::now();
            folder.watch = Watch::Poll;
            folder.poll_at = now;
            folder.answer_by = None;
            match self.watch(&folder, None) {
                Ok(watch) => {
                    folder.watch = watch;
                    folder.root.put_back(None, now);
                }
                Err(why) => self.say_polled(&path, &why),
            }
            self.folders.insert(path, folder);
        }
    }

    /// Takes the watchers that have opened since the last time.
    #[cfg(not(target_os = "linux"))]
    fn take_opened(&mut self) {
        let mut failed = Vec::new();
        for (path, f) in &mut self.folders {
            let Watch::Opening(opened) = &f.watch else {
                continue;
            };
            let why = match opened.try_recv() {
                Err(mpsc::TryRecvError::Empty) => continue,
                Ok(Ok(watcher)) => {
                    f.watch = Watch::Tree(watcher);
                    // What changed before was told to nobody.
                    f.root.put_back(None, Instant::now());
                    continue;
                }
                Ok(Err(why)) => why,
                Err(e) => e.to_string(),
            };
            f.watch = Watch::Poll;
            failed.push((path.clone(), why));
        }
        for (path, why) in failed {
            self.say_polled(&path, &why);
        }
    }

    #[cfg(target_os = "linux")]
    fn watch(
        &mut self,
        folder: &Folder,
        _old: Option<Watch>,
    ) -> std::result::Result<Watch, String> {
        let mut dirs = HashSet::new();
        self.watch_dirs(folder, &mut dirs)?;
        Ok(Watch::Dirs(dirs))
    }

    /// Brings `held` to the directories the folder has now; on failure none of them stays watched.
    #[cfg(target_os = "linux")]
    fn watch_dirs(
        &mut self,
        folder: &Folder,
        held: &mut HashSet<PathBuf>,
    ) -> std::result::Result<(), String> {
        if self.inotify.is_none() {
            let shared = Arc::clone(&self.shared);
            let watcher = notify::recommended_watcher(move |event| shared.event(event))
                .map_err(|e| e.to_string())?;
            self.inotify = Some(watcher);
        }
        let limit = self.tuning.max_watches.unwrap_or_else(|| {
            let system = std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches").ok();
            system
                .and_then(|s| s.trim().parse::<usize>().ok())
                .map_or(8192, |n| n / 2)
        });
        // Nobody tells of a directory made after its parent was read and before it was watched: they
        // are read again until there is none.
        for _ in 0..DIRS_ROUNDS {
            let wanted = directories(folder);
            if wanted == *held {
                break;
            }
            self.watch_these(wanted, held, limit)?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn watch_these(
        &mut self,
        wanted: HashSet<PathBuf>,
        held: &mut HashSet<PathBuf>,
        limit: usize,
    ) -> std::result::Result<(), String> {
        let gone: Vec<PathBuf> = held.difference(&wanted).cloned().collect();
        let Some(inotify) = self.inotify.as_mut() else {
            return Ok(());
        };
        // The ones that went first: a directory that moved keeps the same watch.
        for dir in gone {
            let _ = inotify.unwatch(&dir);
            held.remove(&dir);
            self.watches = self.watches.saturating_sub(1);
        }
        let mut failed = None;
        for dir in wanted {
            if held.contains(&dir) {
                continue;
            }
            if self.watches >= limit {
                failed = Some(format!("max_watches = {limit}"));
                break;
            }
            match inotify.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    held.insert(dir);
                    self.watches += 1;
                }
                Err(e) if matches!(e.kind, notify::ErrorKind::PathNotFound) => {}
                Err(e) if dir.is_dir() => {
                    failed = Some(e.to_string());
                    break;
                }
                Err(_) => {}
            }
        }
        match failed {
            Some(why) => {
                // What this folder holds is left for others.
                for dir in held.drain() {
                    let _ = inotify.unwatch(&dir);
                    self.watches = self.watches.saturating_sub(1);
                }
                Err(why)
            }
            None => Ok(()),
        }
    }

    /// One stream covers the whole tree: a new directory needs nothing.
    #[cfg(not(target_os = "linux"))]
    fn rewalk(&mut self, _path: &Path) {}

    /// Makes again the watches of a folder whose directories changed. Done just before it is
    /// scanned: what was written in a new directory before it is watched is in that scan.
    #[cfg(target_os = "linux")]
    fn rewalk(&mut self, path: &Path) {
        let wanted = |f: &Folder| f.root.rewalk.swap(false, Ordering::SeqCst);
        if !self.folders.get(path).is_some_and(wanted) {
            return;
        }
        if let Some(mut folder) = self.folders.remove(path) {
            lock(&folder.root.ignored_dirs).clear();
            if let Watch::Dirs(mut held) = std::mem::replace(&mut folder.watch, Watch::Poll) {
                match self.watch_dirs(&folder, &mut held) {
                    Ok(()) => folder.watch = Watch::Dirs(held),
                    Err(why) => {
                        folder.poll_at = Instant::now();
                        self.say_polled(path, &why);
                    }
                }
            }
            self.folders.insert(path.to_path_buf(), folder);
        }
    }

    fn forget(&mut self, path: &Path) {
        (self.shared.roots.write().unwrap_or_else(|e| e.into_inner())).remove(path);
        let Some(folder) = self.folders.remove(path) else {
            return;
        };
        #[cfg(target_os = "linux")]
        if let (Watch::Dirs(held), Some(inotify)) = (&folder.watch, self.inotify.as_mut()) {
            for dir in held {
                let _ = inotify.unwatch(dir);
                self.watches = self.watches.saturating_sub(1);
            }
        }
        drop(folder);
        self.said_poll.remove(path);
        self.shared
            .watching
            .store(self.folders.len(), Ordering::SeqCst);
    }

    /// A folder is due: photographs it, unless something says not yet.
    fn look(&mut self, server: &Arc<Server>, path: &Path) {
        if !enabled(&server.home) {
            let all: Vec<PathBuf> = self.folders.keys().cloned().collect();
            for path in all {
                self.forget(&path);
            }
            return;
        }
        let quiet = Duration::from_millis(self.tuning.quiet_ms);
        let max_gap = Duration::from_millis(self.tuning.max_gap_ms);
        let poll = Duration::from_millis(self.tuning.poll_ms);
        let now = Instant::now();
        let free = crate::server::disk_free(&server.home);
        let full = free.is_some_and(|free| free < self.tuning.min_free_mb.saturating_mul(1 << 20));
        let said = self.shared.disk_full.swap(full, Ordering::SeqCst);
        if full && !said {
            eprintln!(
                "{}",
                jig_types::tr!(
                    es: "jig: fotos automáticas paradas: quedan menos de {} MB libres",
                    en: "jig: automatic snapshots stopped: less than {} MB free",
                    self.tuning.min_free_mb
                )
            );
        }
        if !full {
            self.rewalk(path);
        }
        let whole_every = Duration::from_millis(self.tuning.whole_ms);
        let told = self.folders.get(path).and_then(|f| self.told(f));
        let Some(folder) = self.folders.get_mut(path) else {
            return;
        };
        if full {
            folder.after = now + FULL_RETRY.min(poll);
            return;
        }
        let polled = folder.watch.is_polled();
        if polled {
            folder.poll_at = now + spacing(folder.cost, poll);
        }
        // For want of news, and not for something told: with no hurry, and one folder at a time.
        let resting = !polled && told.is_none_or(|at| at > now);
        let mut turn = false;
        if !polled && now >= folder.whole_at {
            if !Manager::worked_in(folder) {
                folder.whole_at = now + whole_every;
            } else if now >= self.rested {
                folder.whole_at = now + whole_every;
                folder.whole = true;
                turn = true;
            } else {
                folder.whole_at = self.rested;
            }
        }
        if resting && !turn {
            return;
        }
        let taken = lock(&folder.root.pending).take();
        folder.active |= taken.is_some();
        if !polled {
            if taken.is_none() && !folder.whole {
                return;
            }
            if let Some(p) = &taken
                && still_writing(&folder.root.path, p, quiet, max_gap, now)
            {
                // Put back as just changed: looked at again after another quiet spell.
                folder.root.put_back(taken, now);
                folder.after = now + quiet;
                return;
            }
            if let Some(p) = &taken
                && !folder.whole
                && !p.unknown
                && all_ignored(&folder.root.path, p)
            {
                return;
            }
        }
        let Some(project) = folder.project.upgrade() else {
            self.forget(path);
            return;
        };
        if !folder.root.path.is_dir() {
            return;
        }
        let started = Instant::now();
        let cpu = jig_fs::process_cpu_time();
        let trial = jig_store::Trial::new(false);
        let id = folder.id.clone();
        // A folder no longer watched may still hold names from when it was.
        let named = match polled || folder.whole {
            true => None,
            false => named(taken.as_ref()),
        };
        #[cfg(test)]
        {
            self.wholes += usize::from(named.is_none());
        }
        let take = || {
            project.try_with_folder(&id, |ctx| {
                if ctx.card.state != FolderState::Busy {
                    return Ok(None);
                }
                let before = ctx.card.photos.last().map(|p| p.id);
                let photo = photograph(ctx, named.as_deref())?;
                let new = before != Some(photo);
                // The photo writes the card too. Read while nobody else can: an order that comes
                // after it is seen.
                let written = card_time(&project, &id);
                Ok(Some((new, written, ctx.card.base, ctx.card.photos.clone())))
            })
        };
        let outcome = match resting {
            true => std::thread::scope(|s| {
                let slow = s.spawn(|| {
                    jig_fs::lower_thread_priority();
                    trial.run(take)
                });
                (slow.join()).unwrap_or_else(|e| std::panic::resume_unwind(e))
            }),
            false => trial.run(take),
        };
        if resting {
            self.rested = Instant::now() + spacing(cost_since(started, cpu), Duration::ZERO);
        }
        match outcome {
            // Somebody is working on it (`sync`, `resolve`, `land`…): after them.
            None => {
                folder.root.put_back(taken, now);
                folder.after = now + quiet;
            }
            Some(Ok(None)) => self.forget(path),
            Some(Ok(Some((new, written, base, photos)))) => {
                folder.said = None;
                if named.is_none() {
                    folder.whole = false;
                    folder.whole_at = now + whole_every;
                    folder.active = false;
                    folder.card = written;
                }
                if new {
                    trim(&project, folder, &base, &photos, &self.tuning);
                }
                folder.cost = cost_since(started, cpu);
                let gap = Duration::from_millis(self.tuning.min_gap_ms);
                folder.after = Instant::now() + spacing(folder.cost, gap);
                // Nobody is working on one that was only checked: nothing of it stays in memory.
                let idle = match new || taken.is_some() {
                    true => RELEASE_AFTER,
                    false => Duration::ZERO,
                };
                folder.release_at = Some(Instant::now() + idle);
            }
            Some(Err(e)) => {
                // It does not fit: it is left out, and taken back what it had stored.
                if e.code == ErrorCode::QuotaExceeded {
                    // Nor are its paths named again.
                    folder.whole = true;
                    project.forget_refused(&id, trial.stored(), false);
                } else {
                    folder.root.put_back(taken, now);
                }
                folder.cost = cost_since(started, cpu);
                folder.after = Instant::now() + spacing(folder.cost, FULL_RETRY.min(poll));
                if folder.said.as_deref() != Some(e.message.as_str()) {
                    eprintln!(
                        "{}",
                        jig_types::tr!(
                            es: "jig: no se pudo guardar la foto automática de {id}: {}",
                            en: "jig: the automatic snapshot of {id} could not be saved: {}",
                            e.message,
                            id = id
                        )
                    );
                    folder.said = Some(e.message);
                }
            }
        }
    }

    /// Lets go of what is remembered of the folders that went quiet: the next photo reads it from disk.
    fn release(&mut self, now: Instant) {
        let mut freed = false;
        for f in self.folders.values_mut() {
            if f.release_at.is_some_and(|at| at <= now) {
                f.release_at = None;
                if let Some(project) = f.project.upgrade() {
                    project.release_folder_cache(&f.id);
                    freed = true;
                }
            }
        }
        if freed {
            jig_fs::trim_heap();
        }
    }
}

/// An automatic photo that could make room.
struct Spare {
    project: Arc<Project>,
    folder: String,
    photo: u64,
    tree: Hash,
    /// Its contents that neither the trunk nor a photo of an order holds.
    holds: Vec<(Hash, u64)>,
}

/// Which of these automatic photos, the oldest first, free `short` bytes: none when not all of
/// them together would, and none that frees nothing. A content is freed with the last photo that
/// holds it. Sizes are those of the files, never less than what they take in the store.
fn oldest_that_free(holds: &[Vec<(Hash, u64)>], short: u64) -> Vec<usize> {
    let mut held: HashMap<Hash, (usize, u64)> = HashMap::new();
    for (hash, size) in holds.iter().flatten() {
        held.entry(*hash).or_insert((0, *size)).0 += 1;
    }
    let all = held
        .values()
        .fold(0u64, |a, (_, size)| a.saturating_add(*size));
    if all < short {
        return Vec::new();
    }
    let (mut freed, mut out) = (0u64, Vec::new());
    for (i, photo) in holds.iter().enumerate() {
        if freed >= short {
            break;
        }
        if photo.is_empty() {
            continue;
        }
        out.push(i);
        for (hash, _) in photo {
            if let Some((left, size)) = held.get_mut(hash) {
                *left -= 1;
                if *left == 0 {
                    freed = freed.saturating_add(*size);
                }
            }
        }
    }
    out
}

/// Takes out of the folders no operation holds the oldest automatic photos that free `short`
/// bytes, and says which contents they named.
fn drop_oldest(trunks: &[Arc<Project>], short: u64) -> HashSet<Hash> {
    let mut needed: HashSet<Hash> = HashSet::new();
    let mut autos = Vec::new();
    let keep = |needed: &mut HashSet<Hash>, project: &Project, tree: &Hash| {
        if let Ok(tree) = project.store.manifest_shared(tree) {
            needed.extend(tree.entries.values().map(|e| e.hash));
        }
    };
    for project in trunks {
        if let Ok((_, tip)) = project.store.tip_manifest_shared() {
            needed.extend(tip.entries.values().map(|e| e.hash));
        }
        for card in project.list_cards().unwrap_or_default() {
            keep(&mut needed, project, &card.base);
            for p in &card.photos {
                if p.reason == AUTO_REASON {
                    autos.push((
                        p.time,
                        Arc::clone(project),
                        card.id.clone(),
                        p.id.0,
                        p.manifest,
                    ));
                } else {
                    keep(&mut needed, project, &p.manifest);
                }
            }
        }
    }
    autos.sort_by_key(|a| (a.0, a.3));
    let spare: Vec<Spare> = (autos.into_iter())
        .map(|(_, project, folder, photo, tree)| {
            let holds = (project.store.manifest_shared(&tree))
                .map(|m| {
                    let mut holds: Vec<(Hash, u64)> = (m.entries.values())
                        .filter(|e| !needed.contains(&e.hash))
                        .map(|e| (e.hash, e.size))
                        .collect();
                    holds.sort_unstable();
                    holds.dedup();
                    holds
                })
                .unwrap_or_default();
            Spare {
                project,
                folder,
                photo,
                tree,
                holds,
            }
        })
        .collect();
    let holds: Vec<Vec<(Hash, u64)>> = spare.iter().map(|s| s.holds.clone()).collect();
    let mut gone = HashSet::new();
    for one in oldest_that_free(&holds, short).iter().map(|i| &spare[*i]) {
        let taken = one
            .project
            .try_with_folder(&one.folder, |ctx| -> Result<()> {
                ctx.card
                    .photos
                    .retain(|p| p.reason != AUTO_REASON || p.id.0 != one.photo);
                // What it remembers of its files names contents about to go.
                ctx.forget_scan();
                ctx.save()
            });
        if matches!(taken, Some(Ok(()))) {
            gone.extend(one.holds.iter().map(|(hash, _)| *hash));
            gone.insert(one.tree);
        }
    }
    gone
}

/// Whether a write seems to be going on: waiting for quiet, a file was touched just now; past the
/// longest gap, the same files have been written all along (bounded by [`LONG_WRITE`] gaps).
fn still_writing(
    root: &Path,
    p: &Pending,
    quiet: Duration,
    max_gap: Duration,
    now: Instant,
) -> bool {
    let age = now.saturating_duration_since(p.first);
    if age >= max_gap * LONG_WRITE {
        return false;
    }
    let recent = || (p.paths.iter()).filter(|(_, s)| now.saturating_duration_since(s.last) < quiet);
    if age >= max_gap {
        return recent().next().is_some()
            && recent().all(|(_, s)| s.first.saturating_duration_since(p.first) < quiet)
            && recent().count() == p.paths.len();
    }
    // A writer whose events come only now and then still moves the time of its file.
    let clock = SystemTime::now();
    p.paths.keys().any(|rel| {
        std::fs::symlink_metadata(root.join(rel))
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|t| clock.duration_since(t).ok())
            .is_some_and(|since| since < quiet)
    })
}

/// Whether nothing of what changed would be in a photo.
fn all_ignored(root: &Path, p: &Pending) -> bool {
    let paths: Vec<RelPath> = p
        .paths
        .keys()
        .filter_map(|k| RelPath::new(k).ok())
        .collect();
    paths.len() == p.paths.len()
        && jig_scan::ignored_among(root, &paths).is_ok_and(|found| found.len() == paths.len())
}

/// The directories of the folder a photo would look into.
#[cfg(target_os = "linux")]
fn directories(folder: &Folder) -> HashSet<PathBuf> {
    let root = &folder.root;
    let mut found = HashSet::from([root.path.clone()]);
    // Where [`SIGNAL`] is written.
    found.extend((root.path.join(SIGNAL).parent().map(Path::to_path_buf)).filter(|d| d.is_dir()));
    let mut level = vec![String::new()];
    while !level.is_empty() {
        let mut below = Vec::new();
        for dir in &level {
            let Ok(entries) = std::fs::read_dir(root.path.join(dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if jig_scan::is_builtin_ignored_name(&name) {
                    continue;
                }
                below.push(match dir.as_str() {
                    "" => name,
                    dir => format!("{dir}/{name}"),
                });
            }
        }
        // One reading of the rules for the whole level.
        let inside: Vec<RelPath> = (below.iter())
            .filter_map(|d| RelPath::new(&format!("{d}/jig-probe")).ok())
            .collect();
        let ignored: HashSet<String> = jig_scan::ignored_among(&root.path, &inside)
            .unwrap_or_default()
            .iter()
            .filter_map(|p| Some(p.as_str().strip_suffix("/jig-probe")?.to_string()))
            .collect();
        below.retain(|d| !ignored.contains(d));
        found.extend(below.iter().map(|d| root.path.join(d)));
        level = below;
    }
    // A directory the rules ignore but for some file of it: the last photo knows it.
    if let Some(project) = folder.project.upgrade()
        && let Ok(card) = crate::card::FolderCard::load(&project.cards_dir(), &folder.id)
        && let Some(last) = card.photos.last()
        && let Ok(manifest) = project.store.manifest_shared(&last.manifest)
    {
        for path in manifest.entries.keys() {
            let mut dir = Path::new(path.as_str()).parent();
            while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
                let whole = root.path.join(d);
                if found.contains(&whole) || !whole.is_dir() {
                    break;
                }
                found.insert(whole);
                dir = d.parent();
            }
        }
    }
    found
}

/// The bytes of the files of `now` that `before` did not hold.
fn added(before: &Manifest, now: &Manifest) -> u64 {
    (now.entries.iter())
        .filter(|(path, e)| before.get(path).is_none_or(|b| b.hash != e.hash))
        .map(|(_, e)| e.size)
        .sum()
}

/// Which automatic photos are over the limits; the newest photo always stays.
fn over_the_limits(
    photos: &[PhotoRecord],
    added: &HashMap<u64, u64>,
    tuning: &Tuning,
    now: u64,
) -> HashSet<u64> {
    let age = tuning.keep_h.saturating_mul(3_600_000);
    let room = tuning.max_mb.saturating_mul(1 << 20);
    let (mut count, mut bytes) = (0usize, 0u64);
    let mut out = HashSet::new();
    for (i, p) in photos.iter().enumerate().rev() {
        if p.reason != AUTO_REASON {
            continue;
        }
        count += 1;
        bytes = bytes.saturating_add(added.get(&p.id.0).copied().unwrap_or(0));
        let over = count > tuning.keep || now.saturating_sub(p.time) > age || bytes > room;
        if over && i + 1 != photos.len() {
            out.insert(p.id.0);
        }
    }
    out
}

/// When the card of a folder was last written.
fn card_time(project: &Project, id: &str) -> Option<SystemTime> {
    let card = project.cards_dir().join(format!("{id}.json"));
    std::fs::metadata(card).ok()?.modified().ok()
}

/// Keeps the automatic photos of the folder within their limits.
fn trim(
    project: &Project,
    folder: &mut Folder,
    base: &jig_types::Hash,
    photos: &[PhotoRecord],
    tuning: &Tuning,
) {
    // Read outside the folder's lock: a large folder has large manifests.
    for (i, p) in photos.iter().enumerate() {
        if p.reason != AUTO_REASON || folder.added.contains_key(&p.id.0) {
            continue;
        }
        let before = i.checked_sub(1).map_or(*base, |i| photos[i].manifest);
        if let (Ok(before), Ok(now)) = (
            project.store.manifest_shared(&before),
            project.store.manifest_shared(&p.manifest),
        ) {
            folder.added.insert(p.id.0, added(&before, &now));
        }
    }
    let over = over_the_limits(photos, &folder.added, tuning, now_ms());
    if !over.is_empty() {
        let _ = project.try_with_folder(&folder.id, |ctx| -> Result<()> {
            ctx.card
                .photos
                .retain(|p| p.reason != AUTO_REASON || !over.contains(&p.id.0));
            ctx.save()
        });
    }
    let held: HashSet<u64> = photos.iter().map(|p| p.id.0).collect();
    folder
        .added
        .retain(|id, _| held.contains(id) && !over.contains(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(id: u64, reason: &str, time: u64) -> PhotoRecord {
        PhotoRecord {
            id: PhotoId(id),
            time,
            manifest: Hash::of(&id.to_le_bytes()),
            reason: reason.into(),
        }
    }

    #[test]
    fn only_automatic_photos_are_trimmed_and_the_newest_stays() {
        let photos = [
            photo(1, "status", 0),
            photo(2, AUTO_REASON, 100),
            photo(3, "land", 100),
            photo(4, AUTO_REASON, 100),
            photo(5, AUTO_REASON, 100),
        ];
        let tuning = Tuning {
            keep: 1,
            max_mb: 1,
            ..Tuning::default()
        };
        let by_count = over_the_limits(&photos, &HashMap::new(), &tuning, 100);
        assert_eq!(by_count, HashSet::from([2, 4]));
        let tuning = Tuning {
            max_mb: 1,
            ..Tuning::default()
        };
        let big = HashMap::from([(2, 10), (4, 2 << 20), (5, 10)]);
        assert_eq!(
            over_the_limits(&photos, &big, &tuning, 100),
            HashSet::from([2, 4])
        );
        let old = over_the_limits(&photos, &HashMap::new(), &Tuning::default(), u64::MAX);
        assert_eq!(old, HashSet::from([2, 4]));
    }

    #[test]
    fn only_the_oldest_photos_that_make_the_room_go() {
        let content = |n: u8| (Hash::of(&[n]), 100);
        // The first holds nothing of its own, and the last two share one content.
        let holds = [
            vec![],
            vec![content(1)],
            vec![content(2), content(3)],
            vec![content(3)],
        ];
        assert_eq!(oldest_that_free(&holds, 1), [1]);
        assert_eq!(oldest_that_free(&holds, 100), [1]);
        assert_eq!(oldest_that_free(&holds, 101), [1, 2]);
        assert_eq!(oldest_that_free(&holds, 300), [1, 2, 3]);
        assert_eq!(
            oldest_that_free(&holds, 301),
            Vec::<usize>::new(),
            "hopeless"
        );
    }

    #[test]
    fn a_photo_that_cost_x_of_cpu_is_not_followed_before_fifty_times_x() {
        let least = Duration::from_secs(10);
        assert_eq!(spacing(Duration::from_millis(40), least), least);
        assert_eq!(
            spacing(Duration::from_millis(4200), least),
            Duration::from_secs(210)
        );
        assert_eq!(spacing(Duration::from_secs(60), least), MOST_SPACING);
    }

    #[test]
    fn a_photo_walks_the_whole_folder_when_the_names_are_not_enough() {
        let now = Instant::now();
        let seen = Seen {
            first: now,
            last: now,
        };
        let mut p = Pending::at(now);
        p.paths.insert("src/a.rs".into(), seen);
        assert_eq!(named(Some(&p)).map(|n| n.len()), Some(1));
        assert_eq!(named(None), None, "nothing was told");
        p.unknown = true;
        assert_eq!(named(Some(&p)), None, "events were lost");
    }

    #[test]
    fn what_was_taken_and_not_photographed_keeps_its_paths() {
        let now = Instant::now();
        let seen = Seen {
            first: now,
            last: now,
        };
        let mut taken = Pending::at(now);
        taken.paths.insert("a".into(), seen);
        let mut since = Pending::at(now);
        since.paths.insert("b".into(), seen);
        since.add(taken);
        assert_eq!(since.paths.len(), 2);
        assert!(!since.unknown);
        let mut lost = Pending::at(now);
        lost.unknown = true;
        since.add(lost);
        assert!(since.unknown);
    }

    #[test]
    fn the_setting_of_the_person_reaches_the_home_of_a_clone() {
        let home = tempfile::tempdir().unwrap();
        let clone = home.path().join("remotes/server");
        std::fs::create_dir_all(&clone).unwrap();
        assert!(enabled(home.path()) && enabled(&clone));
        std::fs::write(home.path().join("config"), "lang = es\nauto_photos = off\n").unwrap();
        assert!(!enabled(home.path()) && !enabled(&clone));
        std::fs::write(clone.join("config"), "auto_photos = on\n").unwrap();
        assert!(enabled(&clone));
    }

    /// A server with an open folder, and the thread of the photos to run a while at a time.
    struct Bench {
        server: Arc<Server>,
        manager: Manager,
        path: PathBuf,
        _dirs: [tempfile::TempDir; 3],
    }

    impl Bench {
        fn new(check_ms: u64, whole_ms: u64) -> Bench {
            let dirs = std::array::from_fn(|_| tempfile::tempdir().unwrap());
            let [home, work, src] = &dirs;
            std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
            let server = Arc::new(Server::open(home.path(), work.path()).unwrap());
            order(
                &server,
                "import",
                serde_json::json!({"project": "demo", "dir": src.path()}),
            );
            let started = order(
                &server,
                "start",
                serde_json::json!({"project": "demo", "task": "t", "agent": "a"}),
            );
            let path = PathBuf::from(started["path"].as_str().unwrap());
            let shared = Arc::new(Shared::default());
            shared.tell(|i| i.resync = true);
            let tuning = Tuning {
                quiet_ms: 100,
                min_gap_ms: 100,
                min_free_mb: 0,
                poll_ms: 300,
                check_ms,
                whole_ms,
                ..Tuning::default()
            };
            let manager = Manager::new(Arc::downgrade(&server), shared, tuning);
            Bench {
                server,
                manager,
                path,
                _dirs: dirs,
            }
        }

        fn run(&mut self, ms: u64) {
            let shared = Arc::clone(&self.manager.shared);
            lock(&shared.inbox).stop = false;
            std::thread::scope(|s| {
                s.spawn(|| self.manager.run());
                std::thread::sleep(Duration::from_millis(ms));
                shared.tell(|i| i.stop = true);
            });
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::write(self.path.join(name), text).unwrap();
        }

        fn autos(&self) -> usize {
            let cards = self.server.project("demo").unwrap().list_cards().unwrap();
            let photos = cards.iter().flat_map(|c| &c.photos);
            photos.filter(|p| p.reason == AUTO_REASON).count()
        }

        fn watched(&self) -> bool {
            self.manager.folders.values().all(|f| !f.watch.is_polled())
        }
    }

    fn order(server: &Arc<Server>, op: &str, args: serde_json::Value) -> serde_json::Value {
        let line = serde_json::json!({"id": "", "op": op, "args": args}).to_string();
        let reply = server.handle_line(line.as_bytes());
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    }

    const NEVER: u64 = 3_600_000;

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_folder_whose_watcher_takes_long_to_open_gets_its_photos_meanwhile() {
        fn slow(shared: Arc<Shared>, path: &Path) -> Opened {
            std::thread::sleep(Duration::from_secs(6));
            open_tree(shared, path)
        }
        let mut b = Bench::new(NEVER, NEVER);
        b.manager.open = slow;
        b.run(500);
        b.write("b.txt", "written meanwhile\n");
        b.run(4000);
        assert_eq!((b.autos(), b.watched()), (1, false));
        b.run(3000);
        assert_eq!((b.autos(), b.watched()), (1, true));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_watcher_that_went_mute_is_opened_again_and_what_it_missed_is_kept() {
        static OPENED: AtomicUsize = AtomicUsize::new(0);
        fn mute_at_first(shared: Arc<Shared>, path: &Path) -> Opened {
            match OPENED.fetch_add(1, Ordering::SeqCst) {
                0 => notify::recommended_watcher(|_| {}).map_err(|e| e.to_string()),
                _ => open_tree(shared, path),
            }
        }
        let mut b = Bench::new(1500, NEVER);
        b.manager.open = mute_at_first;
        b.run(1000);
        b.write("b.txt", "told by nobody\n");
        b.run(400);
        assert_eq!(b.autos(), 0, "it is not mute");
        b.run(5000);
        assert_eq!((b.autos(), b.watched()), (1, true));
        assert_eq!(OPENED.load(Ordering::SeqCst), 2, "opened again only once");
        b.write("c.txt", "told\n");
        b.run(1000);
        assert_eq!(b.autos(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_watcher_that_went_mute_is_opened_again_and_what_it_missed_is_kept() {
        let mut b = Bench::new(1500, NEVER);
        b.run(1000);
        // Its thread ends: the folder still counts as watched and nobody tells of it.
        b.manager.inotify = None;
        b.write("b.txt", "told by nobody\n");
        b.run(400);
        assert_eq!(b.autos(), 0, "it is not mute");
        b.run(5000);
        assert_eq!((b.autos(), b.watched()), (1, true));
        assert!(b.manager.inotify.is_some());
        b.write("c.txt", "told\n");
        b.run(1000);
        assert_eq!(b.autos(), 2);
    }

    #[test]
    fn a_quiet_folder_is_only_asked_and_one_worked_in_is_looked_at_whole_once() {
        let mut b = Bench::new(300, 1500);
        b.run(4000);
        let settled = b.manager.wholes;
        b.run(4000);
        assert_eq!(b.manager.wholes, settled, "nothing was done in it");
        let folder = b.manager.folders.values().next().unwrap();
        // The last time it was asked may have been just now.
        let heard = || folder.root.heard.load(Ordering::SeqCst);
        for _ in 0..100 {
            if !heard() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(heard(), "it was asked");
        assert!(!folder.active && lock(&folder.root.pending).is_none());
        assert_eq!(b.autos(), 0);
        assert!(!b.path.join(SIGNAL).exists());
        // An order of jig that changes nothing in it, and then a change.
        let id = folder.id.clone();
        order(&b.server, "status", serde_json::json!({"folder": id}));
        b.run(4000);
        assert_eq!(b.manager.wholes, settled + 1);
        b.write("b.txt", "told\n");
        b.run(5000);
        // macOS may tell of the same write again after the look: that one counts as news too.
        let looked = b.manager.wholes;
        assert!((settled + 2..=settled + 3).contains(&looked), "{looked}");
        assert_eq!(b.autos(), 1);
        b.run(4000);
        assert_eq!(b.manager.wholes, looked, "nothing else was done in it");
    }
}

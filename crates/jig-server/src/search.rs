//! Search by meaning (contract F10): the index of the trunk's files and of the change cards, and the
//! `search` operation that answers questions. A trunk gets an index when somebody searches it; from
//! then on each `land` is folded into it in the background, appending only what is new.
//!
//! The index lives under `<home>/search/<project>/<embedder id>/`, outside the project directory (the
//! `gc` scans that one for hashes), and can be deleted at any time: the next update rebuilds it.
//! With no model installed the vectors come from the deterministic lexical embedder, so the command
//! always answers; with a model (a helper process, see `jig_search::ProcessEmbedder`) the model's index
//! is built in the background and queries use the lexical one until it is ready.

// lang:begin

use jig_types::{msg, tr};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant, SystemTime};

use jig_search::{
    Ask, Card, Embedder, HashEmbedder, Index, ItemKind, Loaded, ProcessEmbedder, Role, SearchError,
    SourceFile, UpdateStats, is_indexable_path,
};
use jig_store::ByteLru;
use jig_types::{EntryKind, ErrorCode, Hash, JigError, TxId, TxRecord};
use serde_json::{Value, json};

use crate::background::{self, Handle, Lane, Next};
use crate::project::Project;
use crate::util::{InstanceId, Result, lock, now_ms};

/// Longest file the index reads (the crate skips bigger ones anyway; this avoids reading them).
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// The background worker waits this long after a wake-up so a burst of lands is one update.
const DEBOUNCE: Duration = Duration::from_millis(400);
/// Least time between two background updates of one project.
const MIN_GAP: Duration = Duration::from_secs(2);
/// Notes and notes-blob characters that go into a card.
const CARD_NOTES_CHARS: usize = 6000;
/// A model that failed to start is not tried again for this long.
const MODEL_RETRY: Duration = Duration::from_secs(60);
/// Results per list when the request gives no `n`.
const DEFAULT_N: usize = 8;
/// Most chunks of one file in a result.
const PER_FILE: usize = 2;
/// Default ceiling of what one index may take, and so of how big a project can be searched.
pub(crate) const DEFAULT_INDEX_CACHE_BYTES: u64 = 384 << 20;
/// Ceiling of the indexes kept between searches, for all projects together. One that
/// is not searched for a while goes ([`release_unused`]).
const KEPT_INDEX_BYTES: u64 = 128 << 20;
/// An index nobody searched for this long leaves the disk: the next search builds it again.
const DISK_UNUSED: Duration = Duration::from_secs(14 * 24 * 3600);
/// The most the indexes of all projects take on disk; the least recently searched leave first.
pub(crate) const DISK_CAP: u64 = 512 << 20;
/// Its date says when the index beside it was last searched.
const USED_FILE: &str = "used";
/// What a row of an index takes while it is built, roughly: its item, its file and its vector.
const ROW_BYTES: u64 = 1400;

/// The indexes in memory, by project instance and embedder; the least recently asked leaves first.
static INDEXES: LazyLock<ByteLru<(u64, String), Index>> =
    LazyLock::new(|| ByteLru::new(KEPT_INDEX_BYTES));
static INDEX_CAP: AtomicU64 = AtomicU64::new(DEFAULT_INDEX_CACHE_BYTES);
/// One index is built at a time on the whole server: two big ones would add up.
static BUILD: Mutex<()> = Mutex::new(());

/// Sets what the server keeps in memory for all its projects together (`[memory]` of `jigd.toml`):
/// parsed manifests, and search indexes (which also bound what one build may take).
pub fn set_memory_limits(manifest_bytes: u64, index_bytes: u64) {
    jig_store::set_manifest_cache_bytes(manifest_bytes);
    INDEX_CAP.store(index_bytes, Ordering::Relaxed);
    INDEXES.set_cap(index_bytes.min(KEPT_INDEX_BYTES));
    crate::dossier::set_path_cache_bytes(index_bytes / 4);
}

/// Lets go of the indexes not searched in the last `after`: the next search reads them from disk.
pub(crate) fn release_unused(after: Duration) -> bool {
    INDEXES.release_unused(after)
}

/// Bytes of the indexes kept in memory.
pub fn search_cache_held() -> u64 {
    INDEXES.held()
}

enum Model {
    Untried,
    Ready(Arc<ProcessEmbedder>),
    Failed(String, Instant),
}

/// Per-project state of the search.
pub(crate) struct SearchState {
    started: AtomicBool,
    /// A search asked the background to build the model's index.
    wanted: AtomicBool,
    dirty: Mutex<bool>,
    /// The background indexer, once the trunk is served.
    task: OnceLock<Handle>,
    /// One update at a time.
    update: Mutex<()>,
    id: InstanceId,
    model: Mutex<Model>,
    status: Mutex<Status>,
}

impl SearchState {
    /// Held while the index is being written.
    pub(crate) fn update_lock(&self) -> &Mutex<()> {
        &self.update
    }
}

impl std::fmt::Debug for SearchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchState").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Status {
    /// Embedder id and progress (done, total) of the update running now.
    building: Option<(String, usize, usize)>,
    last: Option<Value>,
    last_error: Option<String>,
}

impl Default for SearchState {
    fn default() -> Self {
        SearchState {
            started: AtomicBool::new(false),
            wanted: AtomicBool::new(false),
            // Nothing is built or loaded until a change enters or somebody searches.
            dirty: Mutex::new(false),
            task: OnceLock::new(),
            update: Mutex::new(()),
            id: Default::default(),
            model: Mutex::new(Model::Untried),
            status: Mutex::new(Status::default()),
        }
    }
}

/// Keeps `<home>/search` to what is worth its space. It is all built again from the trunks, so what
/// leaves is: the indexes of projects that are gone, those of an older format, those nobody has
/// searched in [`DISK_UNUSED`] and, over [`DISK_CAP`], the least recently searched. The index of a
/// trunk that is being written stays until the next pass.
pub(crate) fn sweep_disk(home: &Path, open: &[(String, Arc<Project>)], now: SystemTime, cap: u64) {
    let Ok(entries) = std::fs::read_dir(home.join("search")) else {
        return;
    };
    let mut kept: Vec<(SystemTime, u64, PathBuf, Option<&Arc<Project>>)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let key = entry.file_name().to_string_lossy().into_owned();
        let project = open.iter().find(|(k, _)| *k == key).map(|(_, p)| p);
        // One that could not be opened keeps its index.
        let base = key.split('~').next().unwrap_or(&key);
        if project.is_none() && !home.join("projects").join(base).exists() {
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        }
        let Some(_writing) = try_writing(project) else {
            continue;
        };
        for engine in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if jig_search::is_outdated(&engine.path()) {
                let _ = jig_search::remove(&engine.path());
            }
        }
        let (bytes, written) = weigh(&dir);
        if bytes == 0 {
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        }
        let used = std::fs::metadata(dir.join(USED_FILE)).and_then(|m| m.modified());
        // Never searched since this is kept: the date of what was last written starts the count.
        let used = used.unwrap_or_else(|_| {
            mark_used(&dir, written);
            written
        });
        kept.push((used, bytes, dir, project));
    }
    kept.sort_by_key(|(used, ..)| std::cmp::Reverse(*used));
    let mut held = 0;
    for (place, (used, bytes, dir, project)) in kept.into_iter().enumerate() {
        let old = now.duration_since(used).is_ok_and(|age| age > DISK_UNUSED);
        // The one searched last stays whatever it weighs.
        if !old && (place == 0 || held + bytes <= cap) {
            held += bytes;
            continue;
        }
        let Some(_writing) = try_writing(project) else {
            continue;
        };
        if let Some(p) = project {
            INDEXES.retain(|(id, _)| *id != p.search.id.0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The turn to write the index of `project` if nobody has it; none is needed without a project.
fn try_writing(project: Option<&Arc<Project>>) -> Option<Option<MutexGuard<'_, ()>>> {
    match project.map(|p| p.search.update.try_lock()) {
        None => Some(None),
        Some(Ok(turn)) => Some(Some(turn)),
        Some(Err(TryLockError::Poisoned(turn))) => Some(Some(turn.into_inner())),
        Some(Err(TryLockError::WouldBlock)) => None,
    }
}

/// The bytes of the files of the indexes under `dir`, and when one was last written.
fn weigh(dir: &Path) -> (u64, SystemTime) {
    let (mut bytes, mut written) = (0, SystemTime::UNIX_EPOCH);
    for engine in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        for file in std::fs::read_dir(engine.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(meta) = file.metadata() {
                bytes += meta.len();
                written = written.max(meta.modified().unwrap_or(written));
            }
        }
    }
    (bytes, written)
}

fn mark_used(dir: &Path, when: SystemTime) {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(USED_FILE));
    if let Ok(file) = file {
        let _ = file.set_modified(when);
    }
}

impl Project {
    /// Notes that the index of this trunk was searched; a date from the last hour is left alone.
    fn search_used(&self) {
        let root = self.search_root();
        let fresh = std::fs::metadata(root.join(USED_FILE))
            .and_then(|m| m.modified())
            .is_ok_and(|at| {
                at.elapsed()
                    .is_ok_and(|age| age < Duration::from_secs(3600))
            });
        if !fresh && root.exists() {
            mark_used(&root, SystemTime::now());
        }
    }

    fn search_root(&self) -> PathBuf {
        self.home.join("search").join(&self.name)
    }

    /// Whether this trunk has an index on disk.
    pub(crate) fn has_search_index(&self) -> bool {
        self.search_root().exists()
    }

    /// Drops the index, built from records that are no longer the trunk's.
    pub(crate) fn forget_search(&self) -> Result<()> {
        let _update = lock(&self.search.update);
        INDEXES.retain(|(id, _)| *id != self.search.id.0);
        match std::fs::remove_dir_all(self.search_root()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// Starts the background indexer of `project` once, when the server is serving.
pub(crate) fn start_if_serving(project: &Arc<Project>) {
    if !crate::verify::serving(project)
        || project.ext.hooks.upstream.written_elsewhere(project)
        || project.search.started.swap(true, Ordering::SeqCst)
    {
        return;
    }
    if std::env::var("JIG_SEARCH").is_ok_and(|v| v == "off") {
        return;
    }
    let p = Arc::clone(project);
    let mut last: Option<Instant> = None;
    let task = background::spawn(Lane::Search, 0, None, move || {
        if !*lock(&p.search.dirty) {
            return Next::Sleep;
        }
        if p.is_retired() {
            return Next::Done;
        }
        if let Some(wait) = last.and_then(|at| MIN_GAP.checked_sub(at.elapsed())) {
            return Next::After(wait);
        }
        *lock(&p.search.dirty) = false;
        if p.search_background() {
            jig_fs::trim_heap();
            last = Some(Instant::now());
        }
        Next::Sleep
    });
    let _ = project.search.task.set(task);
    // What entered before the task was there.
    if *lock(&project.search.dirty) {
        task.wake_in(DEBOUNCE);
    }
}

fn core_err(e: SearchError) -> JigError {
    JigError::internal(e.0)
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn round4(x: f32) -> f64 {
    (f64::from(x) * 10_000.0).round() / 10_000.0
}

impl Project {
    /// Wakes the background indexer (after each `land`; never waits). What it has to catch up with is
    /// what the trunk already records.
    pub(crate) fn search_notify(&self) {
        *lock(&self.search.dirty) = true;
        if let Some(task) = self.search.task.get() {
            task.wake_in(DEBOUNCE);
        }
    }

    /// Folds what entered into the index of a trunk somebody has searched, or builds the model's index
    /// a search asked for. Says whether it did anything.
    fn search_background(&self) -> bool {
        if self.is_retired() {
            return false;
        }
        let (embedder, _) = self.search_embedder();
        if !(self.search.wanted.swap(false, Ordering::SeqCst)
            || self.search_dir(&embedder.id()).exists())
        {
            return false;
        }
        if let Err(e) = self.search_update(embedder.as_ref(), false) {
            lock(&self.search.status).last_error = Some(e.message.clone());
        }
        true
    }

    /// Asks the background for the model's index, which takes too long to build in a search.
    fn search_want(&self) {
        self.search.wanted.store(true, Ordering::SeqCst);
        self.search_notify();
    }

    fn search_dir(&self, embedder_id: &str) -> PathBuf {
        self.search_root().join(sanitize(embedder_id))
    }

    /// The embedder to use now and, when it is the lexical fallback, why.
    fn search_embedder(&self) -> (Arc<dyn Embedder>, Option<String>) {
        let lexical = |why: String| -> (Arc<dyn Embedder>, Option<String>) {
            (Arc::new(HashEmbedder::default()), Some(why))
        };
        if std::env::var("JIG_SEARCH_ENGINE").is_ok_and(|v| v == "hash") {
            return lexical(
                msg!(
                    es: "motor léxico forzado por JIG_SEARCH_ENGINE=hash",
                    en: "lexical engine forced by JIG_SEARCH_ENGINE=hash"
                )
                .get()
                .into(),
            );
        }
        let dir = std::env::var_os("JIG_EMBED_MODEL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join("models").join("embed"));
        let helper = std::env::var_os("JIG_EMBED_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.home.join("bin").join("jig-embed"));
        if !dir.is_dir() {
            return lexical(tr!(
                    es: "no hay modelo de vectores instalado ({}): respondo con búsqueda léxica, que halla palabras parecidas pero no sinónimos; para activarla, pon ahí config.json, tokenizer.json y model.safetensors y compila jig-embed (embed/)",
                    en: "no embedding model is installed ({}): answering with lexical search, which finds similar words but not synonyms; to enable it, put config.json, tokenizer.json and model.safetensors there and build jig-embed (embed/)",
                dir.display()
            ));
        }
        let mut slot = lock(&self.search.model);
        if matches!(&*slot, Model::Ready(m) if !m.is_alive()) {
            *slot = Model::Failed(
                msg!(es: "el programa auxiliar se cerró", en: "the helper program exited")
                    .get()
                    .into(),
                Instant::now(),
            );
        }
        match &*slot {
            Model::Ready(m) => return (m.clone() as Arc<dyn Embedder>, None),
            Model::Failed(why, at) if at.elapsed() < MODEL_RETRY => {
                return lexical(tr!(
                        es: "el modelo de vectores no está disponible ({why}): búsqueda léxica",
                        en: "the embedding model is not available ({why}): lexical search"
                ));
            }
            _ => {}
        }
        match ProcessEmbedder::spawn(&helper, &dir) {
            Ok(m) => {
                let m = Arc::new(m);
                *slot = Model::Ready(Arc::clone(&m));
                (m as Arc<dyn Embedder>, None)
            }
            Err(e) => {
                *slot = Model::Failed(e.0.clone(), Instant::now());
                lexical(tr!(
                        es: "el modelo de vectores no está disponible ({e}): búsqueda léxica",
                        en: "the embedding model is not available ({e}): lexical search"
                ))
            }
        }
    }

    /// The index of `embedder`: from memory, else from disk (a damaged one is removed and reported).
    fn search_current(&self, embedder: &dyn Embedder) -> Option<Arc<Index>> {
        let id = embedder.id();
        let key = (self.search.id.0, id.clone());
        if let Some(i) = INDEXES.get(&key) {
            return Some(i);
        }
        let dir = self.search_dir(&id);
        match jig_search::load(&dir, &id, embedder.dim()) {
            Loaded::Ready(index) => {
                let index = Arc::new(index);
                INDEXES.insert(key, Arc::clone(&index), index.weight());
                Some(index)
            }
            Loaded::Missing => None,
            Loaded::Damaged(why) => {
                self.ext.event(
                    json!({"event": "search_index_damaged", "project": self.name, "why": why}),
                );
                let _ = jig_search::remove(&dir);
                None
            }
        }
    }

    fn card_text(&self, r: &TxRecord) -> String {
        let mut text = format!("@{} {}\n", r.id.0, r.motive);
        if !r.task.is_empty() {
            text.push_str(&format!("tarea: {}\n", r.task));
        }
        text.push_str(&format!("autor: {}\n", r.author.agent));
        if let Some(hash) = &r.dossier.notes
            && let Ok(bytes) = self.store.read(hash)
        {
            text.push_str(&clip_chars(
                &String::from_utf8_lossy(&bytes),
                CARD_NOTES_CHARS,
            ));
            text.push('\n');
        }
        if let Ok(notes) = self.post_notes().for_tx(r.id.0) {
            for (n, _) in notes {
                text.push_str(&clip_chars(&n.text, 1500));
                text.push('\n');
            }
        }
        let paths: Vec<&str> = r.changes.iter().take(30).map(|c| c.path.as_str()).collect();
        // lang:end
        text.push_str(&format!("archivos: {}\n", paths.join(" ")));
        // lang:begin
        text
    }

    /// Brings the index of `embedder` up to date with the tip, or rebuilds it (`full`).
    /// Serialized: one update at a time per project. Never touches the trunk.
    pub(crate) fn search_update(&self, embedder: &dyn Embedder, full: bool) -> Result<UpdateStats> {
        let _one = lock(&self.search.update);
        let _building = lock(&BUILD);
        if self.is_retired() {
            return Err(JigError::not_found(
                tr!(es: "el proyecto {} no existe", en: "project {} does not exist",
                    self.name
                ),
            ));
        }
        let id = embedder.id();
        let dir = self.search_dir(&id);
        if full {
            INDEXES.remove(&(self.search.id.0, id.clone()));
            jig_search::remove(&dir).map_err(core_err)?;
        }
        let prev = self.search_current(embedder);

        let tip = self.store.tip();
        let manifest = self.store.manifest_at(tip)?;
        let mut hashes: HashMap<String, Hash> = HashMap::new();
        let mut files = Vec::new();
        for (path, entry) in &manifest.entries {
            if matches!(entry.kind, EntryKind::File { .. })
                && entry.size <= MAX_FILE_BYTES
                && is_indexable_path(path.as_str())
            {
                files.push(SourceFile {
                    path: path.as_str().to_string(),
                    hash: entry.hash.to_hex(),
                });
                hashes.insert(path.as_str().to_string(), entry.hash);
            }
        }
        let rows = (files.len() as u64).saturating_add(tip.0);
        let cap = INDEX_CAP.load(Ordering::Relaxed);
        if rows.saturating_mul(ROW_BYTES) > cap {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(
                        es: "este proyecto es demasiado grande para la búsqueda de este servidor ({} archivos; caben unos {})",
                        en: "this project is too large for this server's search ({} files; about {} fit)",
                    files.len(),
                    cap / ROW_BYTES
                ),
            )
            .with_details(json!({"reason": "search_too_large", "files": files.len(), "max": cap / ROW_BYTES})));
        }

        let upto = prev
            .as_ref()
            .map(|p| {
                p.items()
                    .iter()
                    .filter(|i| i.k == ItemKind::Change)
                    .map(|i| i.t)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let mut cards = Vec::new();
        if upto < tip.0 {
            for r in self.store.records(upto + 1..=tip.0)? {
                cards.push(Card {
                    tx: r.id.0,
                    text: self.card_text(&r),
                });
            }
        }
        // A note added to an old change changes its card.
        let with_notes: BTreeSet<u64> = self
            .post_notes()
            .counts()
            .map(|m| m.keys().copied().filter(|t| *t <= upto).collect())
            .unwrap_or_default();
        for tx in with_notes {
            if let Ok(r) = self.store.record(TxId(tx)) {
                cards.push(Card {
                    tx,
                    text: self.card_text(&r),
                });
            }
        }

        // The indexes of others leave before this one is built.
        INDEXES.make_room(rows.saturating_mul(ROW_BYTES));
        jig_fs::trim_heap();

        let read = |p: &str| hashes.get(p).and_then(|h| self.store.read(h).ok());
        let progress = |done: usize, total: usize| {
            lock(&self.search.status).building = Some((id.clone(), done, total));
        };
        progress(0, 0);
        let result = jig_search::update(
            &dir,
            prev.as_deref(),
            embedder,
            &files,
            &read,
            &cards,
            tip.0,
            &progress,
        );
        lock(&self.search.status).building = None;
        let (index, stats) = result.map_err(core_err)?;
        let weight = index.weight();
        INDEXES.insert((self.search.id.0, id.clone()), Arc::new(index), weight);
        let summary =
            json!({"embedder": id, "tip": tip.0, "stats": stats, "time_unix_ms": now_ms()});
        {
            let mut st = lock(&self.search.status);
            st.last = Some(summary.clone());
            st.last_error = None;
        }
        self.ext
            .event(json!({"event": "search_index", "project": self.name, "update": summary}));
        Ok(stats)
    }

    /// `search(project, query, mode, n, reindex)`: the answer to a question, or the state of the index when
    /// `query` is empty.
    pub(crate) fn search_op(
        &self,
        query: &str,
        mode: &str,
        n: Option<u64>,
        reindex: bool,
        over_network: bool,
    ) -> Result<Value> {
        // Turned off, nothing is indexed for a reader from the network, who could fill the memory.
        if over_network && std::env::var("JIG_SEARCH").is_ok_and(|v| v == "off") {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                msg!(
                    es: "la búsqueda está apagada en este servidor",
                    en: "search is turned off on this server"
                )
                .get(),
            )
            .with_details(json!({"reason": "search_off"})));
        }
        if !matches!(mode, "both" | "code" | "changes") {
            return Err(JigError::invalid(
                msg!(
                    es: "modo de búsqueda desconocido: usa both, code o changes",
                    en: "unknown search mode: use both, code or changes"
                )
                .get(),
            ));
        }
        let n = (n.map(|n| n as usize).unwrap_or(DEFAULT_N)).clamp(1, 100);
        let (mut embedder, mut note) = self.search_embedder();
        let model = embedder.is_semantic();
        let mut reindexed = false;
        let mut update = Value::Null;

        if reindex {
            reindexed = true;
            if model {
                // The model takes minutes: rebuild in the background and answer from the lexical index.
                INDEXES.remove(&(self.search.id.0, embedder.id()));
                let _ = jig_search::remove(&self.search_dir(&embedder.id()));
                self.search_want();
                let (e, _) = lexical_pair();
                embedder = e;
                note = Some(msg!(
                    es: "reconstruyendo el índice del modelo en segundo plano; mientras tanto respondo con búsqueda léxica",
                    en: "rebuilding the model index in the background; meanwhile answering with lexical search"
                ).get().into());
            } else {
                update = json!(self.search_update(embedder.as_ref(), true)?);
            }
        }

        let mut index = self.search_current(embedder.as_ref());
        let trunk_tip = self.store.tip().0;
        let building = lock(&self.search.status).building.clone();
        if embedder.is_semantic()
            && (index.is_none() || index.as_ref().is_some_and(|i| i.tip() < trunk_tip))
        {
            self.search_want();
        }
        if embedder.is_semantic() && index.is_none() {
            // No model index yet: the lexical one answers meanwhile.
            let (e, _) = lexical_pair();
            embedder = e;
            note.get_or_insert_with(|| {
                msg!(
                    es: "el índice del modelo se está construyendo en segundo plano; mientras tanto respondo con búsqueda léxica",
                    en: "the model index is being built in the background; meanwhile answering with lexical search"
                ).get().into()
            });
            index = self.search_current(embedder.as_ref());
        }
        if !embedder.is_semantic()
            && index.as_ref().is_none_or(|i| i.tip() < trunk_tip)
            && !query.is_empty()
        {
            // The lexical index is cheap to bring up to date, and the answer should see the latest trunk.
            update = json!(self.search_update(embedder.as_ref(), false)?);
            index = self.search_current(embedder.as_ref());
        }
        let mut out = json!({
            "query": query,
            "mode": mode,
            "engine": {"id": embedder.id(), "semantic": embedder.is_semantic(), "note": note},
            "code": [],
            "changes": [],
            "reindexed": reindexed,
        });
        let state = match (&index, &building) {
            (None, _) => "missing",
            (Some(_), Some(_)) => "building",
            (Some(i), None) if i.tip() < trunk_tip => "stale",
            _ => "fresh",
        };
        out["index"] = json!({
            "state": state,
            "tip": index.as_ref().map(|i| i.tip()),
            "trunk_tip": trunk_tip,
            "rows": index.as_ref().map_or(0, |i| i.rows()),
            "code_rows": index.as_ref().map_or(0, |i| i.count(ItemKind::Code)),
            "change_rows": index.as_ref().map_or(0, |i| i.count(ItemKind::Change)),
            "files": index.as_ref().map_or(0, |i| i.file_count()),
            "building": building.map(|(id, done, total)| json!({"embedder": id, "done": done, "total": total})),
            "last_error": lock(&self.search.status).last_error,
            "update": update,
        });
        if query.trim().is_empty() {
            return Ok(out);
        }
        let Some(index) = index else {
            return Ok(out);
        };
        self.search_used();
        let q = embedder
            .embed(&[query.to_string()], Role::Query)
            .map_err(core_err)?
            .pop()
            .unwrap_or_default();
        let manifest = self.store.manifest_at(self.store.tip())?;
        // Both kinds are asked at once: vectors too big to hold are then read a single time.
        let asks = [
            Ask {
                kind: Some(ItemKind::Code),
                n: if mode == "changes" { 0 } else { n },
                per_file: PER_FILE,
            },
            Ask {
                kind: Some(ItemKind::Change),
                n: if mode == "code" { 0 } else { n },
                per_file: 1,
            },
        ];
        let mut found = index.search_many(&q, &asks).map_err(core_err)?.into_iter();
        let (code, changes) = (found.next(), found.next());
        if mode != "changes" {
            let mut list = Vec::new();
            for hit in code.unwrap_or_default() {
                let item = &index.items()[hit.row];
                let lines = self.snippet(&manifest, &item.p, item.s, item.e);
                list.push(json!({
                    "path": item.p, "start": item.s, "end": item.e,
                    "score": round4(hit.score), "snippet": lines,
                }));
            }
            out["code"] = Value::Array(list);
        }
        if mode != "code" {
            let mut list = Vec::new();
            for hit in changes.unwrap_or_default() {
                let item = &index.items()[hit.row];
                let Ok(r) = self.store.record(TxId(item.t)) else {
                    continue;
                };
                list.push(json!({
                    "tx": r.id.0, "score": round4(hit.score), "motive": r.motive, "task": r.task,
                    "agent": r.author.agent, "time_unix_ms": r.time_unix_ms,
                }));
            }
            out["changes"] = Value::Array(list);
        }
        Ok(out)
    }

    fn snippet(
        &self,
        manifest: &jig_types::Manifest,
        path: &str,
        start: u32,
        end: u32,
    ) -> Vec<String> {
        let Ok(rel) = jig_types::RelPath::new(path) else {
            return Vec::new();
        };
        let Some(entry) = manifest.get(&rel) else {
            return Vec::new();
        };
        let Ok(bytes) = self.store.read(&entry.hash) else {
            return Vec::new();
        };
        String::from_utf8_lossy(&bytes)
            .lines()
            .skip(start.saturating_sub(1) as usize)
            .take((end.saturating_sub(start) + 1) as usize)
            .filter(|l| !l.trim().is_empty())
            .take(3)
            .map(|l| clip_chars(l.trim_end(), 120))
            .collect()
    }
}

fn lexical_pair() -> (Arc<dyn Embedder>, Option<String>) {
    (Arc::new(HashEmbedder::default()), None)
}

// lang:end
#[cfg(test)]
mod tests {
    use super::*;

    fn index(home: &Path, key: &str, bytes: usize, version: u32, searched: SystemTime) -> PathBuf {
        let dir = home.join("search").join(key);
        let engine = dir.join("hash-v1-256");
        std::fs::create_dir_all(&engine).unwrap();
        let meta = format!("{{\"version\":{version}}}");
        std::fs::write(engine.join("meta.json"), meta).unwrap();
        std::fs::write(engine.join("vectors.1.bin"), vec![0u8; bytes]).unwrap();
        mark_used(&dir, searched);
        dir
    }

    #[test]
    fn the_indexes_on_disk_have_a_ceiling_and_a_date() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for name in ["a", "b", "c", "d", "e"] {
            std::fs::create_dir_all(home.join("projects").join(name)).unwrap();
        }
        let now = SystemTime::now();
        let ago = |days: u64| now - Duration::from_secs(days * 24 * 3600);
        let newest = index(home, "a", 600, 2, ago(0));
        let fits = index(home, "b~v1", 300, 2, ago(1));
        let over = index(home, "c", 300, 2, ago(2));
        let old = index(home, "d", 10, 2, ago(15));
        let outdated = index(home, "e", 300, 1, ago(0));
        let gone = index(home, "zz~v1", 10, 2, ago(0));
        sweep_disk(home, &[], now, 1000);
        assert!(newest.exists() && fits.exists(), "what is in use left");
        assert!(!over.exists(), "over the ceiling");
        assert!(!old.exists(), "not searched in two weeks");
        assert!(!outdated.join("hash-v1-256").exists(), "an older format");
        assert!(!gone.exists(), "of a project that is gone");
    }
}

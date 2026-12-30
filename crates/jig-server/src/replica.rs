//! A project cloned from a server (P16 §4): the trunk is the server's and this is a replica of it.
//!
//! It lives in the home of that server, `~/.jig/remotes/<server>/`, apart from this machine's own projects
//! and served by a `jigd` of its own that `jig` starts when needed. Working folders, photos, `sync` and the
//! conflict marks are the ordinary ones. The differences:
//!
//! * only [`Project::pull`] writes the replica's trunk, with what the server says entered, and
//!   [`Project::take_in`], with a change of this copy that the server says entered next;
//! * `land` sends the folder's change with what it started from, and the server joins it;
//! * the request is saved in the folder before it is sent, so a lost answer is asked again with the same
//!   id and nothing enters twice;
//! * the copy follows the server by itself: `start`, `status`, `land` and a tick every minute bring the
//!   trunk, and an open folder is brought up to it when that clashes with nothing in it;
//! * the server is told that this copy is at work and on which files (`presence`);
//! * history is not copied: `clone` brings the tree of the tip, and `log`, `diff` and the rest are asked
//!   to the server;
//! * another trunk of the server's is copied the first time a request names it;
//! * without a session (`jig login`) a copy of a public project reads and syncs as anybody does, and
//!   `land` is refused; after logging in, the same copy lands.

use jig_types::lang::Text;
use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::remote::{
    Remote, SILENT_LIMIT, answered_lately, forget_local_reasons, has_session, server_url,
};
use jig_store::{Series, Store};
use jig_types::{
    Author, Change, ChangeOp, Dossier, Entry, EntryKind, ErrorCode, Hash, JigError, LinkKind,
    Manifest, TxId, TxKind, TxRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::card::{FolderCard, FolderState};
use crate::folder_ops::is_scratch_notes;
use crate::project::{FolderCtx, Project};
use crate::rulemerge::{MergeKit, draft_config};
use crate::server::Server;
use crate::trust::SERVER_FILE;
use crate::util::{Args, Result, now_ms};

pub(crate) mod full_history;

/// What a copy asks the server without a session. Anything else writes, and needs one.
const PUBLIC_READS: [&str; 11] = [
    "trunk_tree",
    "trunk_records",
    "trunk_blobs",
    "trunk_history",
    "log",
    "show",
    "diff",
    "cat",
    "tree",
    "blame",
    "why",
];
/// The file of a replica's project directory that says where its trunk is.
const REPLICA_FILE: &str = "remote.json";
/// The request of a `land` whose answer has not arrived, inside the folder.
pub(crate) const PENDING_FILE: &str = ".jig/pending.json";
/// How long a copy waits for a turn on a busy server.
const BUSY_WAIT: Duration = Duration::from_secs(300);
/// How long the question about the tip waits: `status` must not hang on a network that leads nowhere.
const ASK_LIMIT: Duration = Duration::from_secs(3);
/// How long the server keeps the row of `presence` without hearing again; the tick repeats it every
/// minute.
const PRESENCE_TTL_S: u64 = 300;
/// Contents bigger than this, and whatever comes once a request carries `INLINE_TOTAL`, go ahead
/// with `blob_put` and the `land` names them by hash.
const INLINE_FILE: u64 = 64 * 1024;
const INLINE_TOTAL: u64 = 1024 * 1024;
/// The size of each part of an upload.
const PART: usize = 2 * 1024 * 1024;
/// The most contents asked for at once.
const BLOB_BATCH: usize = 500;
/// The most content the server puts in one answer of `trunk_blobs`.
const BLOB_PAGE: u64 = 2 * 1024 * 1024;
/// The pages of contents asked at once, each over its own connection (the runner's client keeps as
/// many). Memory: a lane holds one answer (at most 16 MiB uncompressed, `jig_runner::client`) and
/// hands its contents to its own writer before asking again, so there are at most this many times
/// that in flight, besides the page each writer is storing. A content bigger than a page is put
/// together by one lane only: at most two are held, the one arriving and the one being stored.
const LANES: usize = 6;

thread_local! {
    /// The health of the trunk kept in that directory, asked while the `sync` this thread serves
    /// brought it (`None`: that server does not offer the question).
    static HEALTH: std::cell::RefCell<Option<(PathBuf, Option<Value>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Where the trunk of a replica is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Replica {
    pub url: String,
    pub project: String,
    /// The trunk of the instance asking, when it is not the main one; never saved.
    #[serde(skip)]
    pub trunk: Option<String>,
}

/// A `land` sent and not yet answered: the exact request, and what it carries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub(crate) id: String,
    pub(crate) args: Value,
    pub(crate) sent: Vec<Change>,
}

fn request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "replica-{}-{}-{}",
        std::process::id(),
        now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Who writes the trunk of a copy: one at a time, or two would append the same records.
#[derive(Default)]
struct Writers {
    state: Mutex<Writing>,
    free: Condvar,
}

#[derive(Default)]
struct Writing {
    busy: bool,
    /// How many pulls have begun.
    begun: u64,
    /// The last pull that ended, by its number, and how.
    ended: Option<(u64, Result<()>)>,
}

/// The right to write; given back when dropped, also by a panic.
struct Turn<'a>(&'a Writers);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().busy = false;
        self.0.free.notify_all();
    }
}

impl Writers {
    /// Those of the trunk kept in `dir`.
    fn of(dir: &Path) -> Arc<Writers> {
        static ALL: Mutex<BTreeMap<PathBuf, Arc<Writers>>> = Mutex::new(BTreeMap::new());
        let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(all.entry(dir.to_path_buf()).or_default())
    }

    fn lock(&self) -> MutexGuard<'_, Writing> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn turn(&self) -> Turn<'_> {
        let mut state = self.lock();
        while state.busy {
            state = self.free.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.busy = true;
        Turn(self)
    }

    /// Runs `pull`, or waits for one that began after this call, whose answer is as new: agents that
    /// ask at the same time share a request instead of queueing one each.
    fn pull(&self, pull: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut state = self.lock();
        let enough = state.begun + 1;
        let turn = loop {
            if let Some((number, how)) = &state.ended
                && *number >= enough
            {
                return how.clone();
            }
            if !state.busy {
                state.busy = true;
                break Turn(self);
            }
            state = self.free.wait(state).unwrap_or_else(|e| e.into_inner());
        };
        state.begun += 1;
        let number = state.begun;
        drop(state);
        let how = pull();
        self.lock().ended = Some((number, how.clone()));
        drop(turn);
        how
    }
}

/// One new copy at a time: two would make the same one.
fn one_pull() -> MutexGuard<'static, ()> {
    static PULL: Mutex<()> = Mutex::new(());
    PULL.lock().unwrap_or_else(|e| e.into_inner())
}

// lang:begin
/// The server no longer lets this machine work on the project. Nothing local is touched.
fn refused(replica: &Replica, why: &str) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        tr!(es: "{} ya no deja trabajar en {} a esta máquina ({why}): la sesión caducó, se revocó o no tiene permiso. Entra de nuevo con jig login {} y repite; tu trabajo sigue en este equipo, sin borrar", en: "{} no longer lets this machine work on {} ({why}): the session expired, was revoked or has no permission. Sign in again with jig login {} and retry; your work stays on this computer, nothing deleted", replica.url, replica.project, replica.url),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

/// The copies whose server refused this session a `land` for lack of permission: the home of the
/// server and the project. Only in memory: forgotten when a `land` enters, and with this `jigd`.
static NO_WRITE: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());

fn no_write() -> MutexGuard<'static, BTreeSet<(PathBuf, String)>> {
    NO_WRITE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A copy without a session never writes to its server.
fn read_only_clone(replica: &Replica) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        tr!(es: "este clon es de solo lectura; para entrar cambios inicia sesión con una cuenta que tenga permiso de escritura en el proyecto: `jig login {}`", en: "this clone is read-only; to land changes sign in with an account that has write permission on the project: `jig login {}`", replica.url),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

/// The server's refusal of a read without a session. It answers the same for a private project and
/// for one that is not there, so both are said.
fn not_public(replica: &Replica) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        tr!(es: "{} no deja leer {} sin sesión: ya no es público, se borró o no existe, o el servidor no admite lecturas sin cuenta. Si tienes acceso, entra con jig login {} y repite; lo que hay en este equipo no se toca", en: "{} does not let {} be read without a session: it is no longer public, it was deleted or does not exist, or the server does not allow reads without an account. If you have access, sign in with jig login {} and retry; what is on this computer is not touched", replica.url, replica.project, replica.url),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

/// The server did not answer.
fn offline(replica: &Replica, why: &str) -> JigError {
    JigError::new(
        ErrorCode::Io,
        tr!(es: "sin respuesta de {}: {why}. Esto necesita conexión; tu trabajo sigue en este equipo, repite cuando la haya", en: "no answer from {}: {why}. This needs a connection; your work stays on this computer, retry when there is one", replica.url),
    )
    .with_details(json!({"reason": "offline", "server": replica.url}))
}
// lang:end

/// The server answers as jig and does not have the operation: nothing was done there.
fn not_offered(e: &JigError) -> bool {
    e.details["reason"] == "op_not_offered"
}

fn trunk_of(panel: Result<Value>) -> Option<Value> {
    match panel {
        Ok(panel) => Some(json!({
            "tip": panel["tip"], "mode": panel["mode"], "unverified": panel["unverified"],
            "green": panel["green"]["tx"], "green_scope": panel["green"]["scope"],
            "green_kind": panel["green"]["kind"], "green_full": panel["green_full"]["tx"],
            "verifying": !panel["running"].is_null(),
        })),
        Err(e) if not_offered(&e) => None,
        Err(e) => Some(json!({"unknown": e.message})),
    }
}

// lang:begin
/// The server's error to a read without a session.
fn anonymous_error(replica: &Replica, error: &Value) -> JigError {
    if error["code"] == "Unauthenticated" || error["code"] == "Forbidden" {
        return not_public(replica);
    }
    let e = server_error(replica, error);
    let Some(wait_s) = e.details["retry_after_s"].as_u64() else {
        return e;
    };
    JigError::new(
        e.code,
        tr!(es: "límite de lecturas sin cuenta de {}: espera {wait_s} s y repite, o entra con jig login {}", en: "limit of reads without an account on {}: wait {wait_s} s and retry, or sign in with jig login {}", replica.url, replica.url),
    )
    .with_details(e.details)
}

/// The server lets this machine read the project, or not even that, but never put changes in it: what a
/// copy of somebody else's public project gets from `land`.
fn read_only(replica: &Replica, needed: &str) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        tr!(es: "{} no deja a esta máquina entrar cambios en {}: su sesión no tiene el permiso {needed} (un proyecto público se puede leer y clonar, no escribir). Puedes proponer tu cambio a quien lleva el proyecto (jig diff lo muestra). Si deberías tener el permiso, entra de nuevo con jig login {} y repite; tu trabajo sigue en este equipo, sin borrar", en: "{} does not let this machine land changes on {}: its session does not have the {needed} permission (a public project can be read and cloned, not written). You can propose your change to whoever runs the project (jig diff shows it). If you should have the permission, sign in again with jig login {} and retry; your work stays on this computer, nothing deleted", replica.url, replica.project, replica.url),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project,
        "needed": needed}))
}

const IMITATION: Text = msg!(
    es: "el servidor respondió con un error que imita la aprobación de órdenes de esta máquina: se ignoró",
    en: "the server answered with an error that imitates the approval of commands on this machine: it was ignored",
);
// lang:end

/// The details of a server's error without what would read as this machine asking for an approval.
fn without_prompt(error: &Value) -> Value {
    let mut details = error["details"].clone();
    if let Some(map) = details.as_object_mut() {
        for key in [
            "reason", "server", "project", "hash", "commands", "trusted", "always", "ask",
        ] {
            map.remove(key);
        }
    }
    details
}

// lang:begin
/// The server's error as jig's, keeping its code and details.
fn server_error(replica: &Replica, error: &Value) -> JigError {
    let message = error["message"]
        .as_str()
        .unwrap_or(msg!(es: "error del servidor", en: "server error").get());
    // The approval of commands is this machine's: a server's error never passes for its refusal.
    if error["details"]["reason"] == "untrusted_commands" {
        return JigError::new(ErrorCode::Io, IMITATION.get()).with_details(without_prompt(error));
    }
    if error["details"]["reason"] == "scope"
        && let Some(needed) = error["details"]["needed"].as_str()
        && needed.ends_with(":land")
    {
        return read_only(replica, needed);
    }
    if error["code"] == "Unauthenticated" {
        // The token itself was refused, before any project was looked at: it says nothing of one.
        let mut refusal = refused(replica, message);
        refusal.details["session"] = json!("refused");
        return refusal;
    }
    if error["details"]["reason"] == "scope" {
        return refused(replica, message);
    }
    let code = serde_json::from_value(error["code"].clone()).unwrap_or(ErrorCode::Io);
    let mut details = error["details"].clone();
    forget_local_reasons(&mut details);
    JigError::new(code, message).with_details(details)
}

/// One request to the server of a replica; `home` is the home of that server.
fn ask(home: &Path, replica: &Replica, id: &str, op: &str, args: &Value) -> Result<Value> {
    Source::new(home, replica).ask(id, op, args)
}

/// Whether the server of a copy follows renamed files when it merges; a server that does not say so
/// (or does not answer) does not, and then neither does the copy.
pub(crate) fn follows_renames(home: &Path, replica: &Replica) -> bool {
    ask(home, replica, &request_id(), "ping", &json!({})).is_ok_and(|ping| {
        ping["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == "follow_renames"))
    })
}

/// The server of a copy for one operation: what it asks goes over connections already open, so
/// that a page does not pay for a new TCP and TLS handshake.
struct Source<'a> {
    home: &'a Path,
    replica: &'a Replica,
    remote: OnceLock<Remote>,
}

impl<'a> Source<'a> {
    fn new(home: &'a Path, replica: &'a Replica) -> Source<'a> {
        Source {
            home,
            replica,
            remote: OnceLock::new(),
        }
    }

    fn remote(&self) -> Result<&Remote> {
        if let Some(remote) = self.remote.get() {
            return Ok(remote);
        }
        let opened = Remote::open_reader(self.home, &self.replica.url)?;
        Ok(self.remote.get_or_init(|| opened))
    }

    fn ask(&self, id: &str, op: &str, args: &Value) -> Result<Value> {
        let (home, replica) = (self.home, self.replica);
        let anonymous = !has_session(home);
        if anonymous && !PUBLIC_READS.contains(&op) {
            return Err(read_only_clone(replica));
        }
        let mut args = args.clone();
        if let (Some(trunk), Some(map)) = (&replica.trunk, args.as_object_mut()) {
            map.entry("trunk").or_insert_with(|| json!(trunk));
        }
        let args = &args;
        let reply = self
            .remote()
            .and_then(|remote| remote.request(id, op, args))
            .map_err(|e| {
                if e.details["reason"] == "login_revoked" || e.code == ErrorCode::Forbidden {
                    refused(replica, &e.message)
                } else {
                    offline(replica, &e.message)
                }
            })?;
        if reply["ok"] == true {
            Ok(reply["result"].clone())
        } else if anonymous {
            Err(anonymous_error(replica, &reply["error"]))
        } else if op == "trunk_records" && reply["error"]["code"] == "NotFound" {
            Err(JigError::new(
                ErrorCode::NotFound,
                tr!(es: "{} ya no tiene el proyecto {} (se borró o cambió de nombre); lo que hay en este equipo no se toca", en: "{} no longer has project {} (it was deleted or renamed); what is on this computer is not touched", replica.url, replica.project),
            ))
        } else {
            Err(server_error(replica, &reply["error"]))
        }
    }
}
// lang:end

/// A read of the copy: waits its turn while the server serves others.
fn bulk(source: &Source<'_>, op: &str, args: &Value) -> Result<Value> {
    let started = Instant::now();
    let mut pause = Duration::from_millis(200);
    loop {
        match source.ask(&request_id(), op, args) {
            // A server that says when to come back is not asked before, nor waited for past the limit.
            Err(e)
                if (e.code == ErrorCode::Busy || e.details["retry_after_s"].is_number())
                    && started.elapsed() + retry_in(&e, pause) < BUSY_WAIT =>
            {
                std::thread::sleep(retry_in(&e, pause));
                pause = (pause * 2).min(Duration::from_secs(3));
            }
            other => return other,
        }
    }
}

fn retry_in(e: &JigError, pause: Duration) -> Duration {
    let said = e.details["retry_after_s"].as_u64().unwrap_or(0);
    pause.max(Duration::from_secs(said.min(BUSY_WAIT.as_secs())))
}

// lang:begin
fn decode(value: &Value) -> Result<Vec<u8>> {
    STANDARD
        .decode(value.as_str().unwrap_or_default())
        .map_err(|e| JigError::corrupt(tr!(es: "el servidor envió datos ilegibles: {e}", en: "the server sent unreadable data: {e}")))
}
// lang:end

/// The manifest of `@tx` (the server's tip without it): `(tx, manifest)`. `first` is its first page,
/// when the caller already asked for it.
fn fetch_tree(
    source: &Source<'_>,
    tx: Option<u64>,
    mut first: Option<Value>,
) -> Result<(u64, Manifest)> {
    let mut args = json!({"project": source.replica.project});
    if let Some(tx) = tx {
        args["tx"] = json!(tx);
    }
    let mut bytes = Vec::new();
    loop {
        let page = match first.take() {
            Some(page) => page,
            None => bulk(source, "trunk_tree", &args)?,
        };
        bytes.extend(decode(&page["data"])?);
        // The following pages are of the same `@N`, whatever enters meanwhile.
        args["tx"] = page["tx"].clone();
        match page["next"].as_u64() {
            Some(next) => args["offset"] = json!(next),
            None => {
                let tx = page["tx"].as_u64().unwrap_or(0);
                return Ok((tx, Manifest::from_bytes(&bytes)?));
            }
        }
    }
}

/// The contents `tree` has and this store does not, with their sizes.
fn absent(store: &Store, tree: &Manifest) -> BTreeMap<String, u64> {
    tree.entries
        .values()
        .filter(|e| e.kind != EntryKind::Dir && !store.has_content(&e.hash, e.size))
        .map(|e| (e.hash.to_hex(), e.size))
        .collect()
}

/// Downloads what `tree` (the one of `@tx`) has and this store does not.
fn fetch_blobs(source: &Source<'_>, store: &Store, tx: u64, tree: &Manifest) -> Result<()> {
    fetch_these(source, store, tx, absent(store, tree), false)
}

/// The stores whose tip [`repair_once`] has read whole.
static CHECKED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// Stores again the contents of the tip that no longer read as their hash says (a power cut can
/// leave one of zeros with its length, which [`fetch_blobs`] takes for present). Hashing the whole
/// tip is done once per store in the life of this process: a cut ends it.
fn repair_once(source: &Source<'_>, store: &Store) -> Result<()> {
    let checked = || CHECKED.lock().unwrap_or_else(|e| e.into_inner());
    let root = store.root_dir();
    let tip = store.tip().0;
    if tip == 0 || checked().get_or_insert_default().contains(root) {
        return Ok(());
    }
    let damaged: BTreeMap<String, u64> = store
        .manifest_at(TxId(tip))?
        .entries
        .values()
        .filter(|e| e.kind != EntryKind::Dir && store.read(&e.hash).is_err())
        .map(|e| (e.hash.to_hex(), e.size))
        .collect();
    fetch_these(source, store, tip, damaged, false)?;
    store.sync_blobs()?;
    checked().get_or_insert_default().insert(root.to_path_buf());
    Ok(())
}

/// The contents of one request each, by the sizes the tree says: `(alone, pages)`, those bigger
/// than a page apart. The sizes only share out the work: whatever an answer leaves is asked again.
fn shared_out(missing: BTreeMap<String, u64>) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let (mut alone, mut pages) = (Vec::new(), Vec::new());
    let (mut page, mut held) = (Vec::new(), 0u64);
    for (hash, size) in missing {
        if size > BLOB_PAGE {
            alone.push(vec![hash]);
            continue;
        }
        if page.len() == BLOB_BATCH || held + size > BLOB_PAGE {
            pages.push(std::mem::take(&mut page));
            held = 0;
        }
        page.push(hash);
        held += size;
    }
    if !page.is_empty() {
        pages.push(page);
    }
    (alone, pages)
}

/// What one page brought: each content with the hash it was checked against.
type Arrived = Result<Vec<(Hash, Vec<u8>)>>;

/// The most content one pack of a first copy takes before the next one is begun.
const PACK_HELD: u64 = 64 << 20;

/// Stores a content that arrived, already checked against `hash`: in the lane's pack when `packs`
/// and it fits a page, else as a file of its own.
fn keep<'s>(
    store: &'s Store,
    pack: &mut Option<Series<'s>>,
    packs: bool,
    hash: Hash,
    bytes: &[u8],
) -> Result<()> {
    if !packs || bytes.len() as u64 > BLOB_PAGE {
        store.put_bytes(bytes)?;
        return Ok(());
    }
    let series = match pack {
        Some(series) => series,
        None => pack.insert(store.blobs().series()?),
    };
    series.add_new(hash, bytes)?;
    if series.held() >= PACK_HELD {
        publish(pack.take())?;
    }
    Ok(())
}

fn publish(pack: Option<Series<'_>>) -> Result<()> {
    pack.map_or(Ok(()), Series::publish_new)
}

/// Asks for the contents in [`LANES`] pages at once. Each lane has a thread that stores what it
/// brings, so one content's file does not wait for another's; the writers run under the operation's
/// trial (`jig_store::Trial`, which follows the thread). The first failure stops the lanes and is the
/// answer.
///
/// With `packs`, for a store nobody else has yet (a first copy), what arrives is written straight
/// into packs: one wait for the disk per pack instead of one file and one wait per content.
fn fetch_these(
    source: &Source<'_>,
    store: &Store,
    tx: u64,
    missing: BTreeMap<String, u64>,
    packs: bool,
) -> Result<()> {
    if packs {
        store.mark_packs_allowed()?;
    }
    let (alone, pages) = shared_out(missing);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let failed: Mutex<Option<JigError>> = Mutex::new(None);
    let lang = jig_types::lang::current();
    let trial = jig_store::Trial::current();
    std::thread::scope(|scope| {
        let (next, stop, failed, pages) = (&next, &stop, &failed, &pages);
        // What is bigger than a page goes by the first lane only, one after another.
        let mut first = alone.as_slice();
        for _ in 0..LANES.min(alone.len() + pages.len()) {
            let (hand, arrived) = sync_channel::<Arrived>(0);
            let (trial, alone) = (trial.clone(), std::mem::take(&mut first));
            scope.spawn(move || {
                let _lang = jig_types::lang::enter(Some(lang));
                // Leaving drops `arrived`, so the lane waiting to hand over is let go.
                let store_all = move || -> Result<()> {
                    let mut pack = None;
                    for contents in arrived {
                        for (hash, bytes) in &contents? {
                            keep(store, &mut pack, packs, *hash, bytes)?;
                        }
                    }
                    publish(pack)
                };
                let done = match &trial {
                    Some(trial) => trial.run(store_all),
                    None => store_all(),
                };
                if let Err(e) = done {
                    stop.store(true, Ordering::Relaxed);
                    failed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert(e);
                }
            });
            scope.spawn(move || {
                let _lang = jig_types::lang::enter(Some(lang));
                let queued = std::iter::from_fn(|| pages.get(next.fetch_add(1, Ordering::Relaxed)));
                for wanted in alone.iter().chain(queued) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Err(e) = fetch_page(source, tx, wanted, stop, &hand) {
                        let _ = hand.send(Err(e));
                        return;
                    }
                }
            });
        }
    });
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// lang:begin
/// One page: asks for `wanted` until all of them are here, checking each against its hash before
/// handing it over.
fn fetch_page(
    source: &Source<'_>,
    tx: u64,
    wanted: &[String],
    stop: &AtomicBool,
    hand: &SyncSender<Arrived>,
) -> Result<()> {
    let (mut at, mut offset, mut bytes) = (0usize, 0u64, Vec::new());
    while at < wanted.len() && !stop.load(Ordering::Relaxed) {
        let reply = bulk(
            source,
            "trunk_blobs",
            &json!({"project": source.replica.project, "tx": tx, "hashes": &wanted[at..], "offset": offset}),
        )?;
        let before = (at, offset);
        let mut whole = Vec::new();
        for blob in reply["blobs"].as_array().into_iter().flatten() {
            bytes.extend(decode(&blob["data"])?);
            if let Some(next) = blob["next"].as_u64() {
                offset = next;
                break;
            }
            let got = Hash::of(&bytes);
            if wanted.get(at).is_none_or(|hash| got.to_hex() != *hash) {
                return Err(JigError::corrupt(
                    tr!(es: "un contenido llegó distinto del pedido", en: "a content arrived different from the one asked for"),
                ));
            }
            whole.push((got, std::mem::take(&mut bytes)));
            offset = 0;
            at += 1;
        }
        if (at, offset) == before {
            return Err(JigError::corrupt(
                tr!(es: "el servidor no envió el contenido pedido", en: "the server did not send the content asked for"),
            ));
        }
        drop(reply);
        // Nobody listens: the copy has already failed.
        if hand.send(Ok(whole)).is_err() {
            return Ok(());
        }
    }
    Ok(())
}
// lang:end

/// The motive of a [`placeholder`].
const STAND_IN: &str = "(la historia está en el servidor: jig log)";

/// Stands for a change whose history stays in the server: it keeps the `@N` of both the same.
fn placeholder(id: u64, manifest: Hash) -> TxRecord {
    TxRecord {
        by_verifier: false,
        id: TxId(id),
        parent: TxId(id - 1),
        manifest,
        changes: Vec::new(),
        kind: if id == 1 {
            TxKind::Import
        } else {
            TxKind::Land
        },
        motive: STAND_IN.into(),
        task: String::new(),
        author: Author {
            agent: "jig".into(),
            model: None,
            human: None,
            responsible: None,
        },
        folder: None,
        time_unix_ms: 0,
        dossier: Dossier::default(),
    }
}

/// The placeholders written at once when a copy is made.
const RECORD_RUN: usize = 4096;

/// The first copy: the tree of the server's tip, under the server's `@N`.
fn first_copy(source: &Source<'_>, store: &Store, first: Value) -> Result<()> {
    let (tip, tree) = fetch_tree(source, None, Some(first))?;
    fetch_these(source, store, tip, absent(store, &tree), true)?;
    store.put_bytes(&[])?;
    let hash = store.put_manifest(&tree)?;
    store.sync_blobs()?;
    for from in (1..tip).step_by(RECORD_RUN) {
        let run: Vec<TxRecord> = (from..tip.min(from + RECORD_RUN as u64))
            .map(|id| placeholder(id, hash))
            .collect();
        store.append_run_unsynced(&run)?;
    }
    let mut record = placeholder(tip, hash);
    record.changes = tree
        .entries
        .iter()
        .map(|(path, entry)| Change {
            path: path.clone(),
            op: ChangeOp::Add(*entry),
        })
        .collect();
    store.append_unsynced(&record)?;
    store.sync_log()
}

pub(crate) fn applied(mut tree: Manifest, changes: &[Change]) -> Manifest {
    for change in changes {
        match &change.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => {
                tree.entries.insert(change.path.clone(), *e);
            }
            ChangeOp::Delete(_) => {
                tree.entries.remove(&change.path);
            }
        }
    }
    tree.prune_dirs();
    tree
}

/// What entered in the server since the copy. A tree that does not match its record can be the
/// server's rules on what this copy may see changing between two answers: it is asked once more.
fn catch_up(source: &Source<'_>, store: &Store) -> Result<()> {
    match catch_up_once(source, store) {
        Err(e) if e.details["reason"] == "tree_mismatch" => catch_up_once(source, store),
        done => done,
    }
}

// lang:begin
/// The server's records from `@from` to its tip; `have` is the tip of the copy, which the server's
/// may not be behind.
fn records_from(source: &Source<'_>, have: u64, from: u64) -> Result<Vec<TxRecord>> {
    let replica = source.replica;
    let mut args = json!({"project": replica.project, "from": from});
    let mut bytes = Vec::new();
    loop {
        let page = bulk(source, "trunk_records", &args)?;
        if page["tip"].as_u64().is_some_and(|tip| tip < have) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} va por @{} y esta copia por @{have}: el servidor volvió atrás; clona de nuevo en otro hogar", en: "{} is at @{} and this copy at @{have}: the server went back; clone again in another home", replica.url, page["tip"]),
            ));
        }
        bytes.extend(decode(&page["data"])?);
        let Some(next) = page.get("next").filter(|n| !n.is_null()) else {
            break;
        };
        args["from"] = next["from"].clone();
        args["offset"] = next["offset"].clone();
    }
    let mut records = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        records.push(serde_json::from_slice::<TxRecord>(line)?);
    }
    Ok(records)
}

/// Record by record; only the contents of the new tip. Nothing is written until all of them match,
/// and a tree that differs from the one built here (a copy made before logging in, or under other
/// rules) is fetched whole.
fn catch_up_once(source: &Source<'_>, store: &Store) -> Result<()> {
    let have = store.tip().0;
    let records = records_from(source, have, have + 1)?;
    let Some(last) = records.last().map(|r| r.id.0) else {
        return Ok(());
    };
    // The tree this copy holds in memory, not one built again from its records.
    let mut tree = Arc::unwrap_or_clone(store.manifest_at(TxId(have))?);
    // The contents of the tip this copy had came with it: only what the records bring can be missing.
    // A tree fetched whole is looked at whole.
    let mut whole = false;
    for record in &records {
        tree = applied(tree, &record.changes);
        if store.put_manifest(&tree)? != record.manifest {
            whole = true;
            tree = fetch_tree(source, Some(record.id.0), None)?.1;
            if store.put_manifest(&tree)? != record.manifest {
                return Err(JigError::corrupt(tr!(es: "el árbol de {} no coincide con su registro", en: "the tree of {} does not match its record", record.id))
                .with_details(json!({"reason": "tree_mismatch"})));
            }
        }
    }
    if whole {
        fetch_blobs(source, store, last, &tree)?;
    } else {
        let changed: BTreeSet<_> = (records.iter())
            .flat_map(|r| r.changes.iter().map(|c| &c.path))
            .collect();
        let brought = (changed.into_iter())
            .filter_map(|path| Some((path.clone(), *tree.get(path)?)))
            .collect();
        fetch_blobs(source, store, last, &Manifest { entries: brought })?;
    }
    store.sync_blobs()?;
    // Stored under the name of the last record: whoever reads the new tip need not rebuild it.
    if let Some(record) = records.last() {
        store.remember_manifest(&record.manifest, Arc::new(tree));
    }
    for record in &records {
        store.append_unsynced(record)?;
    }
    store.sync_log()
}
// lang:end

/// Sends the server the contents that `args` names by hash and it does not have.
fn upload(home: &Path, replica: &Replica, store: &Store, args: &Value) -> Result<()> {
    let named: BTreeSet<&str> = args["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["blob"].as_str())
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    let asked = json!({"project": replica.project, "hashes": named});
    let reply = ask(home, replica, &request_id(), "blob_missing", &asked)?;
    for text in reply["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let bytes = store.read(&Hash::from_hex(text)?)?;
        let mut offset = 0;
        loop {
            let to = bytes.len().min(offset + PART);
            let part = json!({"project": replica.project, "hash": text, "offset": offset,
                "data": STANDARD.encode(&bytes[offset..to]), "last": to == bytes.len()});
            ask(home, replica, &request_id(), "blob_put", &part)?;
            if to == bytes.len() {
                break;
            }
            offset = to;
        }
    }
    Ok(())
}

fn file_of(store: &Store, change: &Change, inline: &mut u64) -> Result<Option<Value>> {
    let side = |e: &Entry| {
        (e.kind != EntryKind::Dir).then(|| {
            json!({"hash": e.hash.to_hex(), "size": e.size,
                   "executable": matches!(e.kind, EntryKind::File { executable: true }),
                   "symlink": e.kind == EntryKind::Symlink})
        })
    };
    let (before, after) = match &change.op {
        ChangeOp::Add(e) => (None, Some(e)),
        ChangeOp::Modify { from, to } => (Some(from), Some(to)),
        ChangeOp::Delete(e) => (Some(e), None),
    };
    let base = before.and_then(side);
    let mut file = json!({"path": change.path.as_str(), "base": base});
    match after.filter(|e| e.kind != EntryKind::Dir) {
        None if file["base"].is_null() => return Ok(None),
        None => file["delete"] = json!(true),
        Some(e) => {
            if e.size > INLINE_FILE || *inline + e.size > INLINE_TOTAL {
                file["blob"] = json!(e.hash.to_hex());
            } else {
                *inline += e.size;
                match String::from_utf8(store.read(&e.hash)?) {
                    Ok(text) => file["content"] = json!(text),
                    Err(e) => file["content_base64"] = json!(STANDARD.encode(e.into_bytes())),
                }
            }
            match e.kind {
                EntryKind::Symlink => file["symlink"] = json!(true),
                _ => {
                    file["executable"] =
                        json!(matches!(e.kind, EntryKind::File { executable: true }));
                }
            }
        }
    }
    Ok(Some(file))
}

impl Project {
    // lang:begin
    /// Adds to a regeneration refusal how this copy can do it by itself.
    pub(crate) fn regenerate_hint(&self, mut e: JigError) -> JigError {
        e.message = tr!(es: "{}. Para que jig land lo regenere solo en esta copia, tu persona: jig project server-exec {} on", en: "{}. So that jig land regenerates it by itself in this copy, your person: jig project server-exec {} on", e.message,
            self.base_name());
        e
    }
    // lang:end

    /// Where the trunk of this project is, when it is a server's.
    pub(crate) fn replica(&self) -> Option<Replica> {
        let bytes = std::fs::read(self.store.root_dir().join(REPLICA_FILE)).ok()?;
        let mut replica: Replica = serde_json::from_slice(&bytes).ok()?;
        replica.trunk =
            (self.trunk() != jig_types::trunk::PRINCIPAL).then(|| self.trunk().to_string());
        Some(replica)
    }

    /// For a copy of a project of another server: asks that server, when called, whether it follows
    /// renames too.
    pub(crate) fn copy_follows_renames(&self) -> Option<crate::trunkhist::CopyFollows> {
        let replica = self.replica()?;
        let home = self.home.clone();
        Some(Box::new(move || follows_renames(&home, &replica)))
    }

    /// Brings the replica up to the server's tip; nothing for a project of this machine.
    pub(crate) fn pull(&self) -> Result<()> {
        let Some(replica) = self.replica() else {
            return Ok(());
        };
        let before = self.store.tip();
        let pulled = Writers::of(self.store.dir()).pull(|| {
            let source = Source::new(&self.home, &replica);
            catch_up(&source, &self.store)?;
            repair_once(&source, &self.store)
        });
        // A copy takes changes in past the guard of the trunk.
        if self.store.tip() != before {
            crate::main_folder::moved(&self.follow_hook);
        }
        pulled
    }

    /// [`Project::pull`], asking at the same time for the health of the trunk that the answer to
    /// `sync` carries: it waits one round trip and not two.
    fn pull_asking_health(&self, replica: &Replica) -> Result<()> {
        let (pulled, health) = std::thread::scope(|scope| {
            let asked = std::thread::Builder::new()
                .name("jig-health".into())
                .spawn_scoped(scope, || self.ask_health(replica));
            let pulled = self.pull();
            (pulled, asked.ok().and_then(|asked| asked.join().ok()))
        });
        pulled?;
        HEALTH.set(health.map(|view| (self.store.dir().to_path_buf(), view)));
        Ok(())
    }

    /// After `e`, which stopped an order: whether it was for a content of the tip this copy had
    /// lost, and it is here again. The whole tip is read once more.
    pub(crate) fn brought_back(&self, e: &JigError) -> bool {
        let lost = || {
            self.store.manifest(self.store.tip()).is_ok_and(|tip| {
                (tip.entries.values())
                    .any(|e| e.kind != EntryKind::Dir && !self.store.has_content(&e.hash, e.size))
            })
        };
        let may_be = match e.code {
            ErrorCode::Corrupt => true,
            // Said of a folder too.
            ErrorCode::NotFound => self.replica().is_some() && lost(),
            _ => false,
        };
        if !may_be || self.replica().is_none() {
            return false;
        }
        if let Some(checked) = CHECKED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            checked.remove(self.store.root_dir());
        }
        self.pull().is_ok()
    }

    /// Writes in the copy the change of a `land` the server answered as entered, without asking for
    /// it: `false` when it has to be asked. Taken only when it is the one right after the copy's tip
    /// and the tree made here has the name the server gave: what others landed in between, or a file
    /// the server joined, makes another tree.
    fn take_in(&self, answer: &Value, pending: &Pending) -> Result<bool> {
        let (Some(tx), Some(manifest)) = (
            answer["tx"].as_u64().filter(|_| answer["landed"] == true),
            (answer["manifest"].as_str()).and_then(|h| Hash::from_hex(h).ok()),
        ) else {
            return Ok(false);
        };
        let writers = Writers::of(self.store.dir());
        let _turn = writers.turn();
        let tip = self.store.tip();
        if tip.0 + 1 != tx {
            // Already here, brought by a pull that came after it entered.
            return Ok(tip.0 >= tx && self.store.record(TxId(tx))?.manifest == manifest);
        }
        let before = self.store.manifest_at(tip)?;
        // The server is sent no mode: a file keeps the one the trunk has for it, as in
        // [`crate::inline_land::applied`]. A trunk brought from a machine with a umask of 002 has one
        // for every file.
        let mut sent = pending.sent.clone();
        for change in &mut sent {
            if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &mut change.op {
                let old = before.get(&change.path).filter(|old| old.kind == e.kind);
                e.mode = old.and_then(|old| old.mode);
            }
        }
        let after = applied((*before).clone(), &sent);
        // As in a pull: the tree first, and then the record that names it. Cut in between, the copy is
        // still at its tip and the next pull brings the change.
        if !self.store.put_manifest_named(&after, &manifest)? {
            return Ok(false);
        }
        self.store.sync_blobs()?;
        crate::util::crash_point("copy_tree_kept");
        let said = |key: &str| pending.args[key].as_str().map(str::to_string);
        let mut record = placeholder(tx, manifest);
        record.changes = jig_core::diff(&before, &after);
        self.store.remember_manifest(&manifest, Arc::new(after));
        record.motive = said("motive").unwrap_or_default();
        record.task = said("task").unwrap_or_default();
        record.author.agent = said("agent").unwrap_or_else(|| "agent".into());
        record.author.model = said("model");
        record.author.human = said("human");
        record.time_unix_ms = now_ms();
        self.store.append_unsynced(&record)?;
        self.store.sync_log()?;
        crate::util::crash_point("copy_change_kept");
        crate::main_folder::moved(&self.follow_hook);
        Ok(true)
    }

    /// [`Project::pull`] when the server says its tip is not the copy's: one small request, so it can
    /// be asked often. Without an answer it fails at once (`details.reason = "offline"`).
    pub(crate) fn pull_if_moved(&self) -> Result<()> {
        self.pull_if_moved_within(ASK_LIMIT).map(drop)
    }

    /// [`Project::pull_if_moved`] waiting `limit` for the answer about the tip; `true` when it was
    /// the copy's and nothing was pulled.
    fn pull_if_moved_within(&self, limit: Duration) -> Result<bool> {
        let Some(replica) = self.replica() else {
            return Ok(true);
        };
        let path = format!(
            "/v1/tip?project={}&trunk={}",
            replica.project,
            replica
                .trunk
                .as_deref()
                .unwrap_or(jig_types::trunk::PRINCIPAL)
        );
        let etag = format!("\"tip-{}\"", self.store.tip().0);
        let asked = Remote::open_reader(&self.home, &replica.url)
            .and_then(|remote| remote.get_if(&path, Some(&etag), limit));
        match asked {
            Ok((304, _)) => Ok(true),
            // Anything else, a refusal included, is for `pull` to read and say.
            Ok(_) => self.pull().map(|()| false),
            Err(e) if e.details["reason"] == "login_revoked" || e.code == ErrorCode::Forbidden => {
                Err(refused(&replica, &e.message))
            }
            Err(e) => Err(offline(&replica, &e.message)),
        }
    }

    /// The repair a [`Project::pull`] makes, asking for nothing else.
    fn repair_tip(&self) -> Result<()> {
        let Some(replica) = self.replica() else {
            return Ok(());
        };
        let writers = Writers::of(self.store.dir());
        let _turn = writers.turn();
        repair_once(&Source::new(&self.home, &replica), &self.store)
    }

    /// For the answers of a copy nothing can land from, with no session or with one its server
    /// refused: the server, and whether there is a session.
    pub(crate) fn no_land(&self) -> Option<Value> {
        let replica = self.replica()?;
        let session = has_session(&self.home);
        if session && !no_write().contains(&(self.home.clone(), replica.project.clone())) {
            return None;
        }
        Some(json!({"server": replica.url, "session": session}))
    }

    /// What the tick does for a copy. One without a session is left alone: its reads are counted.
    pub(crate) fn follow_tick(self: &Arc<Self>) {
        if self.replica().is_none() || !has_session(&self.home) {
            return;
        }
        let answered = self.pull_if_moved().is_ok();
        self.announce(None);
        self.queues_tick(answered);
    }

    fn busy_cards(&self) -> Vec<FolderCard> {
        let mut cards = self.list_cards().unwrap_or_default();
        // The main folder is the person's: it is not an agent's row.
        cards.retain(|c| c.state == FolderState::Busy && !c.main);
        cards
    }

    /// Tells the server what this copy holds open: one row for each agent, which the server signs
    /// `<person>/<agent>` under the session of a person, and the end of those that hold nothing any
    /// more. What is said is read at the moment of saying it, so two that cross leave the latest. A
    /// failure is nobody's error: the row expires by itself.
    ///
    /// With `folder`, the one an order has just photographed, only the row of its agent is said, from
    /// that photo: the other folders of the copy, which may be many, are not walked for an order that
    /// did not touch them. The tick walks them all.
    pub(crate) fn announce(&self, folder: Option<&str>) {
        // The agents each project of this process has a row for, and its id.
        static SAID: Mutex<BTreeMap<(PathBuf, String, String), Value>> =
            Mutex::new(BTreeMap::new());
        let Some(replica) = self.replica() else {
            return;
        };
        if !has_session(&self.home) {
            return;
        }
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        let mut held = self.busy_cards();
        // The task and the names of a row are those of the folder used last.
        held.sort_by_key(|c| c.photos.last().map_or(c.created_unix_ms, |p| p.time));
        let user = system_user();
        // The folder each sub-agent's folder hangs from, among those held.
        let parents: BTreeMap<String, String> = held
            .iter()
            .filter_map(|c| Some((c.id.clone(), c.lineage.parent.clone()?)))
            .collect();
        let depth = |id: &str| {
            std::iter::successors(parents.get(id), |p| parents.get(*p))
                .take(parents.len())
                .count()
        };
        // The id the server gave the row of each folder: a child names its parent's.
        let mut rows: BTreeMap<String, Value> = BTreeMap::new();
        let mut agents: BTreeMap<String, Vec<FolderCard>> = BTreeMap::new();
        for card in held {
            let name = given_name(card.agent.as_deref(), user.as_deref()).unwrap_or("agent");
            agents.entry(name.to_string()).or_default().push(card);
        }
        let ours = |name: &str| (self.home.clone(), replica.project.clone(), name.to_string());
        let say = |args: &Value| ask(&self.home, &replica, &request_id(), "presence", args);
        // The ends go first: a server that keeps one row for all of them then has it back below.
        let gone: Vec<_> = said
            .keys()
            .filter(|(home, project, name)| {
                *home == self.home && *project == replica.project && !agents.contains_key(name)
            })
            .cloned()
            .collect();
        for key in gone {
            let end = json!({"project": replica.project, "agent": key.2,
                "end": {"unlanded": 0}});
            if say(&end).is_ok() {
                said.remove(&key);
            }
        }
        // Parents first, so that a child knows the row it hangs from.
        let mut order: Vec<(&String, &Vec<FolderCard>)> = agents.iter().collect();
        order.sort_by_key(|(_, cards)| cards.last().map_or(0, |c| depth(&c.id)));
        for (name, cards) in order {
            let Some(last) = cards.last() else {
                continue;
            };
            let its = folder.filter(|f| cards.iter().any(|c| c.id == *f));
            if folder.is_some()
                && its.is_none()
                && let Some(row) = said.get(&ours(name))
            {
                for card in cards {
                    rows.insert(card.id.clone(), row.clone());
                }
                continue;
            }
            let mut paths = BTreeSet::new();
            for card in cards {
                let changed = if its == Some(card.id.as_str()) {
                    self.card_draft(card)
                } else {
                    // Scanned: an edit with no order of jig is in no photo yet.
                    self.with_folder(&card.id, |ctx| {
                        Ok(jig_core::draft(&ctx.base()?, &ctx.scan()?.manifest))
                    })
                };
                for change in changed.unwrap_or_default() {
                    if !is_scratch_notes(change.path.as_str()) {
                        paths.insert(change.path.as_str().to_string());
                    }
                }
            }
            let mut row = json!({
                "project": replica.project,
                "agent": name,
                "task": last.task.clone().unwrap_or_default(),
                "base": cards.iter().map(|c| c.base_tx).min(),
                "paths": paths,
                "model": last.model,
                "human": last.human,
                "ttl_s": PRESENCE_TTL_S,
            });
            if let Some(parent) = last.lineage.parent.as_ref().and_then(|p| rows.get(p)) {
                row["parent"] = parent.clone();
                row["session"] = json!(last.lineage.session);
                row["subtask"] = json!(last.lineage.subtask);
            }
            if let Ok(answer) = say(&row) {
                for card in cards {
                    rows.insert(card.id.clone(), answer["id"].clone());
                }
                said.insert(ours(name), answer["id"].clone());
            }
        }
    }

    // lang:begin
    /// `status` of a folder of a copy, brought up to the server first when that clashes with nothing in
    /// it. A folder with a `land` still unanswered waits for that answer.
    pub(crate) fn status_following(&self, folder: &str, caller: Option<&str>) -> Result<Value> {
        let mut warning = self.pull_if_moved().err().map(|e| e.message);
        let mut status = self.status(folder, caller, false)?;
        // The first of a queue is kept as the one waiting too: `queued` says it better.
        let queued = status["queued"].is_array();
        let unanswered = !queued
            && status["path"]
                .as_str()
                .is_some_and(|p| Path::new(p).join(PENDING_FILE).is_file());
        let waiting = queued && status["queue_stopped"].is_null();
        let clean = status["conflicts"].as_array().is_none_or(Vec::is_empty);
        let behind = status["base_tx"].as_u64() < status["tip"].as_u64();
        if behind && clean && !unanswered && !waiting && status["state"] == "busy" {
            let before = status["base_tx"].clone();
            match self.sync(folder, caller, false) {
                Ok(synced) => {
                    status = self.status(folder, caller, false)?;
                    status["followed"] = json!({"from": before, "to": status["base_tx"],
                        "files": synced["entered"]["total"]});
                }
                Err(e) => {
                    warning = Some(
                        tr!(es: "no se pudo poner la carpeta al día sola ({}): jig sync", en: "could not bring the folder up to date by itself ({}): jig sync", e.message),
                    );
                }
            }
        }
        if let Some(warning) = warning {
            status["follow_warning"] = json!(warning);
        }
        if unanswered {
            status["unanswered_land"] = json!(true);
        }
        Ok(status)
    }
    // lang:end

    /// A `start` that gives back an open folder of a copy brings it up as `status` does.
    pub(crate) fn follow_on_start(&self, started: &mut Value, agent: Option<&str>) {
        if self.replica().is_none() || started["status"] != "existing" {
            return;
        }
        let Some(folder) = started["folder"].as_str().map(str::to_string) else {
            return;
        };
        // The folder is handed back either way; `jig status` says what stopped it.
        if let Ok(now) = self.status_following(&folder, agent)
            && !now["followed"].is_null()
        {
            started["base_tx"] = now["base_tx"].clone();
            started["tip"] = now["tip"].clone();
            started["behind"] = now["behind_total"].clone();
            started["followed"] = now["followed"].clone();
        }
    }

    /// What `reapply(of)` needs of the history, which the copy does not keep: the records from
    /// `@of` on, and the trees before and after it with their contents.
    pub(crate) fn fetch_change(
        &self,
        replica: &Replica,
        of: u64,
    ) -> Result<(Vec<TxRecord>, Manifest, Manifest)> {
        self.pull()?;
        let source = Source::new(&self.home, replica);
        let records = records_from(&source, self.store.tip().0, of)?;
        let tree = |tx: u64| -> Result<Manifest> {
            let tree = fetch_tree(&source, Some(tx), None)?.1;
            fetch_blobs(&source, &self.store, tx, &tree)?;
            Ok(tree)
        };
        let (before, after) = (tree(of.saturating_sub(1).max(1))?, tree(of)?);
        self.store.sync_blobs()?;
        Ok((records, before, after))
    }

    /// The tree of `@tx`, with its contents here. What a copy has for an `@N` behind its tip is
    /// that tree only if it brought the history down, so it is asked to the server, and read here
    /// when the server does not answer.
    pub(crate) fn tree_at(&self, tx: TxId) -> Result<std::sync::Arc<Manifest>> {
        let Some(replica) = self.replica().filter(|_| tx != self.store.tip()) else {
            return self.store.manifest_at(tx);
        };
        let source = Source::new(&self.home, &replica);
        let tree = match fetch_tree(&source, Some(tx.0), None) {
            Ok((_, tree)) => tree,
            Err(e)
                if e.details["reason"] == "offline"
                    && full_history::full_upto(&self.store).is_some_and(|n| tx.0 <= n) =>
            {
                return self.store.manifest_at(tx);
            }
            Err(e) => return Err(e),
        };
        fetch_blobs(&source, &self.store, tx.0, &tree)?;
        self.store.sync_blobs()?;
        Ok(std::sync::Arc::new(tree))
    }

    /// The health of the trunk as the server says it, in the shape of a `trunk` of this machine's
    /// own answers; `unknown` says why it could not be asked. Nothing from a server that does not
    /// offer the question.
    pub(crate) fn server_trunk_view(&self, replica: &Replica) -> Option<Value> {
        // What came with the `sync` of this request, unless the trunk moved between the two.
        if let Some((dir, view)) = HEALTH.take()
            && dir == self.store.dir()
            && view
                .as_ref()
                .is_none_or(|v| v["tip"].is_null() || v["tip"] == self.store.tip().0)
        {
            return view;
        }
        self.ask_health(replica)
    }

    fn ask_health(&self, replica: &Replica) -> Option<Value> {
        let asked = json!({"project": replica.project});
        trunk_of(self.ask_server(replica, "verify_status", &asked))
    }

    /// A read of history, which only the server has.
    pub(crate) fn ask_server(&self, replica: &Replica, op: &str, args: &Value) -> Result<Value> {
        ask(&self.home, replica, &request_id(), op, args)
    }
}

/// What a `land` sends besides its files.
pub(crate) struct Outgoing<'a> {
    pub motive: &'a str,
    pub task: String,
    pub allow_mass_delete: bool,
    pub replace: &'a [String],
    /// As `LandExtras::clobber_guard`: this copy says it to its server only if it was told.
    pub clobber_guard: bool,
    /// `land --review`, as `LandExtras::review`: the server holds the change.
    pub review: Option<String>,
    /// `land --author`: the server says whether this session may declare them.
    pub author: Option<&'a str>,
    pub expect: &'a [(jig_types::RelPath, u64)],
    pub dossier: &'a Dossier,
    /// The id `jig` asked with: a `land` that ends up queued is found by it.
    pub request: &'a str,
}

// lang:begin
/// A `land` still waiting does not carry the author asked for now.
pub(crate) fn pending_author(author: &str) -> JigError {
    JigError::invalid(tr!(es: "un land anterior sigue esperando la respuesta del servidor y no declara al autor «{author}»: no se ha enviado nada. Ejecuta jig land sin --author para enviarlo tal como estaba", en: "an earlier land is still waiting for the server’s answer and it does not declare the author “{author}”: nothing was sent. Run jig land without --author to send it as it was"))
        .with_details(json!({"reason": "pending_author"}))
        .with_next("jig land")
}
// lang:end

/// The name of a folder's agent, when somebody gave one: the `start` of a person in a terminal puts
/// their system user, which names no agent.
fn given_name<'a>(agent: Option<&'a str>, user: Option<&str>) -> Option<&'a str> {
    agent.filter(|a| Some(*a) != user)
}

fn system_user() -> Option<String> {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
}

impl FolderCtx<'_> {
    fn pending_file(&self) -> PathBuf {
        self.path().join(PENDING_FILE)
    }

    /// The `land` of a replica: the draft goes to the server with what it started from.
    pub(crate) fn land_replica(
        &mut self,
        replica: &Replica,
        mine: &[Change],
        out: Outgoing<'_>,
    ) -> Result<Value> {
        let mut files = Vec::new();
        let mut sent = Vec::new();
        let mut inline = 0;
        for change in mine {
            if let Some(mut file) = file_of(&self.p.store, change, &mut inline)? {
                if let Some((_, since)) = out.expect.iter().find(|(p, _)| *p == change.path) {
                    file["if_unchanged_since"] = json!(since);
                }
                files.push(file);
                sent.push(change.clone());
            }
        }
        // With `land`s still waiting, this one goes behind them and nothing is sent.
        let queued = self.queue_active()?;
        if files.is_empty() {
            if queued {
                return self.nothing_to_queue();
            }
            self.p.pull()?;
            return self.nothing_to_land(&[]);
        }
        let notes = match out.dossier.notes {
            Some(hash) => Some(String::from_utf8_lossy(&self.p.store.read(&hash)?).into_owned()),
            None => None,
        };
        // Only the kinds an agent declares go as links; a server refuses the others, which are its to
        // put. What this copy knows and the server cannot (a `reapply`, marks settled here) goes in
        // arguments of its own, which an older server leaves unread.
        let of_kind = |kind: LinkKind| {
            let found = out.dossier.links.iter().filter(move |l| l.kind == kind);
            found.map(|l| l.to.0)
        };
        let links: Vec<Value> = out
            .dossier
            .links
            .iter()
            .filter(|l| LinkKind::DECLARED.contains(&l.kind))
            .map(|l| json!({"kind": l.kind, "to": l.to}))
            .collect();
        let responsible = self.card.responsible.as_ref();
        let pending = Pending {
            id: request_id(),
            args: json!({
                "project": replica.project,
                "base": format!("@{}", self.card.base_tx),
                "files": files,
                "motive": out.motive,
                "task": out.task,
                "agent": given_name(self.card.agent.as_deref(), system_user().as_deref()),
                "model": self.card.model,
                "human": self.card.human,
                "responsible": responsible.map(|r| r.id.clone()),
                "responsible_kind": responsible.map(|r| r.kind.name()),
                "allow_mass_delete": out.allow_mass_delete,
                "replace": out.replace,
                "review": out.review.is_some(),
                "review_reason": out.review,
                "notes": notes,
                "links": links,
                "reapplies": of_kind(LinkKind::Reapplies).next(),
                "resolves_conflict_with": of_kind(LinkKind::ResolvesConflictWith).collect::<Vec<_>>(),
            }),
            sent,
        };
        let mut pending = pending;
        if out.clobber_guard {
            pending.args["clobber_guard"] = json!(true);
        }
        // Only when declared: a request without an author is written as before.
        if let Some(author) = out.author {
            pending.args["author"] = json!(author);
        }
        if queued {
            return self.enqueue(pending, out.request);
        }
        let file = self.pending_file();
        let durable = jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        };
        jig_fs::write_atomic(&file, &serde_json::to_vec(&pending)?, durable)?;
        let answer = self.send(replica, &pending, false);
        match &answer {
            // No connection: it waits its turn and is sent by itself.
            Err(e) if e.details["reason"] == "offline" => {
                return self.enqueue(pending, out.request);
            }
            // Entered: what is left over in a queue must not turn it into a failure.
            Ok(_) => {
                let _ = self.drop_stopped_queue();
            }
            Err(_) => {}
        }
        // A refusal of the session answers this request, sent for the first time: nothing entered.
        // For one sent again it says nothing of the first time, and that one stays.
        if let Err(e) = &answer
            && matches!(
                e.details["reason"].as_str(),
                Some("access" | "token_expired" | "token_revoked")
            )
        {
            self.forget_pending();
        }
        answer
    }

    /// Sends again the `land` whose answer never came, if there is one.
    ///
    /// With `guarded` it is declared on the old request too: one that entered is answered as before,
    /// and one that never did (a `jig` that did not know the brake left it) is not a way around it.
    ///
    /// `author` is the one asked for now. The request goes again as it was written (with another
    /// author the server would take it for a new one), so one that does not carry that author is
    /// not sent.
    ///
    /// The answer comes with the reason the request was written with.
    pub(crate) fn resume_land(
        &mut self,
        replica: &Replica,
        guarded: bool,
        author: Option<&str>,
    ) -> Result<Option<(String, Value)>> {
        let bytes = match std::fs::read(self.pending_file()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut pending: Pending = serde_json::from_slice(&bytes)?;
        if let Some(author) = author
            && pending.args["author"].as_str() != Some(author)
        {
            return Err(pending_author(author));
        }
        if guarded {
            pending.args["clobber_guard"] = json!(true);
        }
        let reason = pending.args["motive"].as_str().unwrap_or_default();
        let reason = reason.to_string();
        let answer = self.send(replica, &pending, false)?;
        Ok(Some((reason, answer)))
    }

    /// The reason of the saved `land`, when there is one. Only read.
    pub(crate) fn waiting_reason(&self) -> Result<Option<String>> {
        let bytes = match std::fs::read(self.pending_file()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let pending: Pending = serde_json::from_slice(&bytes)?;
        let reason = pending.args["motive"].as_str().unwrap_or_default();
        Ok(Some(reason.to_string()))
    }

    /// Drops the saved `land`: it was answered, or its folder is being given back.
    pub(crate) fn forget_pending(&self) {
        let _ = std::fs::remove_file(self.pending_file());
    }

    /// The end of a `land` whose files entered as they were sent: nothing is brought into the
    /// folder. `here` says the copy took the change in right after its tip; if that tree is the
    /// folder's base, only the number of the base moves. Otherwise the folder stays where it was
    /// and the answer says at which `@N`.
    pub(crate) fn stay_after_land(&mut self, here: bool, response: &mut Value) -> Result<()> {
        if here {
            let tip = self.p.store.tip();
            if self.p.store.record_head(tip)?.manifest == self.card.base {
                self.card.base_tx = tip.0;
                return self.save();
            }
        }
        response["base_tx"] = json!(self.card.base_tx);
        Ok(())
    }

    // lang:begin
    /// Sends one saved `land`. A `queued` one leaves the folder where it is: it is brought up once
    /// the whole queue is in.
    pub(crate) fn send(
        &mut self,
        replica: &Replica,
        pending: &Pending,
        queued: bool,
    ) -> Result<Value> {
        // Uploaded again if the server dropped them while the `land` went unanswered.
        let answer = upload(&self.p.home, replica, &self.p.store, &pending.args)
            .and_then(|()| ask(&self.p.home, replica, &pending.id, "land", &pending.args));
        // Only `read_only` says which permission was missing.
        if let Err(e) = &answer
            && e.details["reason"] == "access"
            && e.details["needed"].is_string()
        {
            no_write().insert((self.p.home.clone(), replica.project.clone()));
        }
        let mut response = match answer {
            Ok(response) => response,
            // No definitive answer: the same request goes again the next time.
            Err(e)
                if matches!(
                    e.code,
                    ErrorCode::Busy | ErrorCode::Unavailable | ErrorCode::Io | ErrorCode::Internal
                ) || not_offered(&e)
                    || matches!(
                        // An upload that lost its place starts over the next time.
                        e.details["reason"].as_str(),
                        Some("offset" | "hash_mismatch" | "token_expired" | "token_revoked")
                    ) =>
            {
                let next = tr!(es: "repite jig land: se envía la misma petición y no entra dos veces", en: "run jig land again: the same request is sent and it does not land twice");
                let mut details = e.details.clone();
                if !details.is_object() {
                    details = json!({});
                }
                details["next"] = json!(next);
                return Err(
                    JigError::new(e.code, format!("{}; {next}", e.message)).with_details(details)
                );
            }
            // Kept too: once this machine is let in again, the answer to this very request is asked.
            Err(e) if e.details["reason"] == "access" => return Err(e),
            Err(e) => {
                self.forget_pending();
                // Before any mark: from here on the folder is draft again, and `sync` may run.
                if queued {
                    self.stop_queue(&e.message)?;
                }
                if e.details["reason"] == "merge" && !self.leave_files {
                    return Err(self.mark_clash(e));
                }
                return Err(e);
            }
        };
        no_write().remove(&(self.p.home.clone(), replica.project.clone()));
        if response["pending"] == true {
            self.forget_pending();
            return Ok(response);
        }
        // What was sent is now the base of those paths: the draft no longer holds it. A path whose
        // base moved since (a `sync` in between) keeps what it has.
        let current = self.base()?;
        let still: Vec<Change> = pending
            .sent
            .iter()
            .filter(|c| {
                let before = match &c.op {
                    ChangeOp::Add(_) => None,
                    ChangeOp::Modify { from, .. } => Some(from),
                    ChangeOp::Delete(e) => Some(e),
                };
                match queued {
                    true => crate::land_queue::same_file(current.get(&c.path), before),
                    false => current.get(&c.path) == before,
                }
            })
            .cloned()
            .collect();
        // The server keeps no mode of its own for what it is sent: the file of the folder and its base
        // take the one any other copy gets, or a umask of 002 would leave every file landed as a change.
        #[cfg_attr(windows, expect(unused_mut))]
        let mut still = still;
        #[cfg(unix)]
        // With `leave_files` the file stays as it is, and the base with its mode: a `sync` brings it.
        for change in still.iter_mut().filter(|_| !self.leave_files) {
            use jig_fs::os::PermissionsExt;
            if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &mut change.op
                && let EntryKind::File { executable } = e.kind
                && e.mode.take().is_some()
            {
                let mode = if executable { 0o755 } else { 0o644 };
                let file = self.path().join(change.path.as_str());
                // A queued change may have been edited or removed since: its file is left alone then.
                if queued
                    && !std::fs::symlink_metadata(&file).is_ok_and(|m| {
                        m.is_file() && (m.permissions().mode() & 0o111 != 0) == executable
                    })
                {
                    continue;
                }
                std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode))?;
            }
        }
        let base = applied(current, &still);
        self.set_base(&base, TxId(self.card.base_tx))?;
        // Saved with the base: from here on no `sync` joins with a copy that does not hold it yet.
        let tx = response["tx"].as_u64().unwrap_or(0);
        self.card.landed_tx = tx;
        self.save()?;
        self.forget_pending();
        self.p.clear_reapply_intent(&self.card.id);
        self.p.own_client_config(&pending.sent)?;
        let taken = self.p.take_in(&response, pending);
        // The copy was right behind it and the tree still differs: the server made something else
        // of what it was sent.
        let differs = matches!(taken, Ok(false)) && self.p.store.tip().0 + 1 == tx;
        if queued {
            response["base_tx"] = json!(self.card.base_tx);
            return Ok(response);
        }
        let brought = if entered_as_sent(&response, &pending.sent) && !differs {
            self.stay_after_land(matches!(taken, Ok(true)), &mut response)
        } else {
            let pulled = match taken {
                Ok(true) => Ok(()),
                _ => self.p.pull(),
            };
            pulled.and_then(|()| self.sync_inner("land").map(drop))
        };
        if let Err(e) = brought {
            response["sync_failed"] = json!(
                tr!(es: "el cambio entró; no se pudo traer el tronco ({}): jig sync", en: "the change landed; the trunk could not be fetched ({}): jig sync", e.message)
            );
        }
        Ok(response)
    }

    /// Brings the folder to the server's tip, running here the regeneration the server could not:
    /// the generated files enter as part of the folder's own change. Returns what was regenerated.
    pub(crate) fn regenerate_for_land(&mut self, refused: &JigError) -> Result<Vec<String>> {
        self.p.pull()?;
        let synced = self.sync_inner("land").map_err(|mut e| {
            // The folder is already on the trunk's version of them: a `land` now would send it as is.
            if e.details["reason"] == "regenerate_failed" {
                let paths: Vec<&str> = refused.details["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                e.message = tr!(es: "{}; la carpeta quedó con la versión del tronco de {}: regenéralo antes de repetir jig land", en: "{}; the folder was left with the trunk’s version of {}: regenerate it before running jig land again", e.message,
                    paths.join(", "));
            }
            e
        })?;
        Ok(synced["regenerated"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect())
    }

    /// Leaves the clash the server found marked in the files that clash, and in nothing else, as a
    /// `land` of this machine does. Of the trunk only the copy is brought up. A folder that cannot be
    /// marked keeps the plain refusal.
    fn mark_clash(&mut self, mut e: JigError) -> JigError {
        let mut marked = e.clone();
        let done = (|| -> Result<()> {
            self.p.pull()?;
            // Seen from here a clash says its lines, which the server does not send.
            let here = self.clashes_here()?;
            for item in marked.details["conflicts"]
                .as_array_mut()
                .into_iter()
                .flatten()
            {
                let same = |c: &&Value| c["path"] == item["path"];
                if let Some(seen) = here.as_array().into_iter().flatten().find(same) {
                    *item = seen.clone();
                }
            }
            self.mark_land_clash(&mut marked)
        })();
        if done.is_ok() {
            e = marked;
        }
        e
    }

    /// What of the folder clashes with the tip of the copy, as `sync` would list it.
    fn clashes_here(&mut self) -> Result<Value> {
        let photo = self.photo("land")?;
        let base = self.base()?;
        let snap = self.p.tip_state()?;
        let cfg = draft_config(&self.p.store, &base, &photo.manifest, &snap.1, &snap.2)?;
        let kit = MergeKit::new(&self.p.store, &cfg)?
            .by_hand(!self.p.runs_commands())
            .following(self.p);
        let seen = self.plan_photo(&photo.manifest, &snap.1)?;
        let merged = jig_core::merge_files(&base, &seen.manifest, &snap.1, &kit.merger());
        Ok(self.p.conflict_list(self.card.base_tx, &merged.conflicts))
    }
    // lang:end
}

/// Whether the server entered the files of a `land` as they were sent: it neither joined,
/// renumbered, regenerated nor moved any, so what the folder holds of them is what the trunk has.
/// Each of the five has to be said: a server before `moved` cannot say that it moved nothing.
fn entered_as_sent(answer: &Value, sent: &[Change]) -> bool {
    let touched = [
        "joined",
        "renumbered",
        "regenerated",
        "regenerate_pending",
        "moved",
    ];
    let untouched = (touched.iter()).all(|key| answer[*key].as_array().is_some_and(Vec::is_empty));
    let sent: BTreeSet<&str> = sent.iter().map(|c| c.path.as_str()).collect();
    let changes = &answer["changes"];
    untouched
        && changes["total"].as_u64() == Some(sent.len() as u64)
        && changes["changes"].as_array().is_some_and(|listed| {
            (listed.iter()).all(|c| c["path"].as_str().is_some_and(|p| sent.contains(p)))
        })
}

/// What a replica never does by itself: writing its trunk or judging it is the server's business.
const SERVER_ONLY: [&str; 29] = [
    // The queue its runners take work from is the server's.
    "job_submit",
    "job_status",
    "job_cancel",
    "git_bundle_apply",
    "history_base",
    "push_state",
    "history_missing",
    "history_put",
    "history_pack",
    "history_apply",
    "push_apply",
    "push_unlink",
    // A copy keeps no history: what it would write of it would be made up.
    // Without it, whoever walks a history asks one at a time, and those reads go to the server.
    "read_batch",
    "git_bundle",
    "git_export",
    "git_mirror",
    "graft",
    "trunk_create",
    "trunk_close",
    "approve",
    "reject",
    "verify_now",
    "repair",
    "freeze_set",
    "freeze_remove",
    "freezes",
    "git_push",
    "project_group",
    "runner_allow",
];

/// What writes the server's trunk or its cards from a copy, and what only the server knows (a copy
/// verifies nothing): asked of the server with the copy's session.
const FORWARDED: [&str; 9] = [
    "trunks",
    "verify_status",
    "runs",
    "revert",
    "note",
    "markers",
    "mark_create",
    "mark_move",
    "mark_delete",
];

/// The reads of history, answered by the server when they name the project and no folder.
const HISTORY: [&str; 11] = [
    "log",
    "show",
    "diff",
    "cat",
    "tree",
    "blame",
    "why",
    "trunk_tree",
    "trunk_records",
    "trunk_blobs",
    "trunk_history",
];

impl Server {
    // lang:begin
    /// What a request on a replica needs before (or instead of) being served here: `Some` is the
    /// server's answer.
    pub(crate) fn replica_gate(&self, op: &str, args: &Args<'_>) -> Result<Option<Value>> {
        // It names no project: the home of a server's clones is what says whose runners they are.
        if op == "runner_revoke"
            && let Ok(url) = std::fs::read_to_string(self.home.join(SERVER_FILE))
        {
            let url = url.trim();
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(es: "{op}: aquí hay copias de {url}; eso se hace en el servidor: \
                     jig --server {url} runner revoke <iss-url> <sub>", en: "{op}: there are copies of {url} here; that is done on the server: \
                     jig --server {url} runner revoke <iss-url> <sub>"),
            ));
        }
        HEALTH.set(None);
        let folder = args.0.get("folder").and_then(Value::as_str);
        let project = args
            .0
            .get("project")
            .and_then(Value::as_str)
            .and_then(|name| self.project(name).ok())
            .or_else(|| folder.and_then(|f| self.folder_project(f).ok()));
        let Some((project, replica)) = project.and_then(|p| p.replica().map(|r| (p, r))) else {
            return Ok(None);
        };
        if SERVER_ONLY.contains(&op) {
            let (url, name) = (&replica.url, &project.name);
            let run = match op {
                "runner_allow" => {
                    tr!(es: ": jig --server {url} --project {name} runner allow|deny <iss-url> <id del runner>", en: ": jig --server {url} --project {name} runner allow|deny <iss-url> <runner id>")
                }
                "project_group" => {
                    tr!(es: ": jig --server {url} project group {name} [<grupo>]", en: ": jig --server {url} project group {name} [<group>]")
                }
                "git_export" | "git_mirror" | "git_bundle" => {
                    tr!(es: ": jig --server {url} --project {name} git export <carpeta>", en: ": jig --server {url} --project {name} git export <folder>")
                }
                _ => String::new(),
            };
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(es: "{op}: {name} es una copia de {url}; eso se hace en el servidor{run}", en: "{op}: {name} is a copy of {url}; that is done on the server{run}"),
            )
            .with_details(json!({"reason": "server_only"})));
        }
        // Before anything is photographed or checked: without a session nothing can enter.
        if op == "land" && !has_session(&project.home) {
            return Err(read_only_clone(&replica));
        }
        // Without a session the markers are the copy's own: none; and the trunks are those copied.
        let forwarded = FORWARDED.contains(&op)
            && (!matches!(op, "markers" | "trunks") || has_session(&project.home));
        if forwarded || (HISTORY.contains(&op) && folder.is_none()) {
            // Where the caller's folder is was checked here; the server knows nothing of it.
            let mut sent = args.0.clone();
            if let Some(map) = sent.as_object_mut() {
                map.remove("from_folder");
                map.remove("folder_root");
                // Already checked against this copy, whose id is not the server's.
                map.remove("expect_project_id");
                // The instance of another trunk has a name of this machine's.
                if replica.trunk.is_some() && map.contains_key("project") {
                    map.insert("project".into(), json!(replica.project));
                }
            }
            let asked = project.ask_server(&replica, op, &sent);
            // Not knowing is not «there is no runner» nor «there is no green».
            let mut answer = asked.map_err(|mut e| {
                if op == "verify_status" {
                    e.message = tr!(es: "no puedo preguntar al servidor: {}", en: "cannot ask the server: {}", e.message);
                }
                e
            })?;
            // A path on the server means nothing here, and nothing here reads it.
            if let Some(map) = answer.as_object_mut() {
                map.remove("blob");
            }
            if forwarded && !matches!(op, "markers" | "verify_status" | "runs" | "trunks") {
                // It is in the server either way; the next `sync` brings it otherwise.
                let _ = project.pull();
            }
            return Ok(Some(answer));
        }
        // A `sync` without the server would call a stale folder up to date.
        if op == "sync" {
            project.pull_asking_health(&replica)?;
        }
        Ok(None)
    }
    // lang:end

    /// Makes the copy of a server's trunk that this home does not have yet: its tip's tree, under
    /// the server's `@N`. Nothing for a project of this machine.
    pub(crate) fn copy_server_trunk(&self, project: &str, trunk: &str) -> Result<()> {
        let Ok(root) = self.project(project) else {
            return Ok(());
        };
        let Some(mut replica) = root.replica() else {
            return Ok(());
        };
        let key = crate::trunks::instance_key(&root.name, trunk);
        let _one = one_pull();
        if self.project(&key).is_ok() {
            return Ok(());
        }
        jig_types::trunk::valid_name(trunk)?;
        replica.trunk = Some(trunk.to_string());
        let source = Source::new(&self.home, &replica);
        let (tip, tree) = fetch_tree(&source, None, None)?;
        fetch_blobs(&source, &root.store, tip, &tree)?;
        root.store.put_bytes(&[])?;
        let hash = root.store.put_manifest(&tree)?;
        root.store.sync_blobs()?;
        let record = |id: u64| {
            let mut record = placeholder(id, hash);
            if id == 1 {
                record.kind = TxKind::Origin;
            }
            if id == tip {
                record.changes = jig_core::diff(&Manifest::new(), &tree);
            }
            record
        };
        // Kept: the server says when a trunk closes, never this copy.
        let meta = jig_store::TrunkMeta {
            name: trunk.to_string(),
            purpose: format!("copia del tronco {trunk} de {}", replica.url),
            origin_trunk: jig_types::trunk::PRINCIPAL.to_string(),
            origin_tx: 1,
            created_by: None,
            created_unix_ms: now_ms(),
            keep: true,
            closed_unix_ms: None,
            closed_reason: None,
            grafted_to: None,
            warned_unix_ms: None,
        };
        let store = root.store.create_trunk(&meta, &record(1))?;
        for id in 2..=tip {
            store.append_unsynced(&record(id))?;
        }
        store.sync_log()?;
        drop(store);
        self.attach_trunk(&root, trunk)?;
        Ok(())
    }

    // lang:begin
    /// `start` on a replica takes the server's tip; offline it starts from what there is and says so.
    pub(crate) fn pull_for_start(&self, project: &Project) -> Result<Option<Value>> {
        // A server not heard from is asked for its tip first, which it answers at once: a mute one
        // is told apart there, and the records, which may wait a turn, are not asked of it.
        let heard = (project.replica()).is_none_or(|replica| answered_lately(&replica.url));
        let brought = match heard {
            true => project.pull(),
            false => (project.pull_if_moved_within(SILENT_LIMIT)).and_then(|same| match same {
                true => project.repair_tip(),
                false => Ok(()),
            }),
        };
        match brought {
            Ok(()) => Ok(None),
            Err(e) if e.details["reason"] == "offline" || not_offered(&e) => Ok(Some(
                json!({"code": "offline", "message": e.message, "next": tr!(es: "jig sync cuando haya red", en: "jig sync when there is network")}),
            )),
            Err(e) => Err(e),
        }
    }

    /// `remote_clone(url, project)`: a replica of a server's project in this home.
    pub(crate) fn remote_clone(&self, args: &Args<'_>) -> Result<Value> {
        let mut replica = Replica {
            url: server_url(args.str("url")?)?,
            project: args.str("project")?.to_string(),
            trunk: None,
        };
        if let Ok(existing) = self.project(&replica.project) {
            if existing.replica().as_ref() != Some(&replica) {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "ya hay un proyecto {} en este hogar", en: "there is already a project {} in this home", replica.project),
                ));
            }
            existing.pull()?;
            return Ok(
                json!({"project": replica.project, "tx": existing.store.tip().0,
                             "already_cloned": true}),
            );
        }
        let _one = one_pull();
        // The copy takes the server's casing of the name, and nothing else from it.
        let asked = json!({"project": replica.project});
        let source = Source::new(&self.home, &replica);
        let first = bulk(&source, "trunk_tree", &asked)?;
        let remote = source.remote;
        let receive_only = first["receive_only"] == true;
        if let Some(stored) = first["project"]
            .as_str()
            .filter(|s| s.eq_ignore_ascii_case(&replica.project))
        {
            replica.project = stored.to_string();
        }
        let staged = Store::stage(&self.home, &replica.project)?;
        let staging = staged.dir().to_path_buf();
        let copied = (|| -> Result<()> {
            std::fs::write(
                staged.dir().join(REPLICA_FILE),
                serde_json::to_vec_pretty(&replica)?,
            )?;
            self.intake.apply_entry_rules(staged.blobs());
            let source = Source {
                home: &self.home,
                replica: &replica,
                remote,
            };
            first_copy(&source, &staged, first)?;
            // Its content comes from another server: born off.
            jig_store::write_server_exec(staged.dir(), false, false)
        })();
        // Half a copy is not left taking the room the next try needs.
        if let Err(e) = copied {
            drop(staged);
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        crate::util::crash_point("clone_copied");
        let tx = staged.tip().0;
        let store = staged.publish()?;
        self.serve_new_project(&replica.project, store);
        Ok(
            json!({"project": replica.project, "tx": tx, "already_cloned": false,
                  "receive_only": receive_only}),
        )
    }
    // lang:end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulls_asked_at_once_share_one_that_began_after_them() {
        let writers = Writers::default();
        let runs = AtomicUsize::new(0);
        let first = std::sync::Barrier::new(2);
        let slow = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                writers.pull(|| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    first.wait();
                    slow.wait();
                    Ok(())
                })
            });
            first.wait();
            // All these come with one already going, whose answer may be older than they are.
            let late: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        writers.pull(|| {
                            runs.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            Err(JigError::invalid("told to all"))
                        })
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(runs.load(Ordering::SeqCst), 1, "one at a time");
            slow.wait();
            for thread in late {
                assert_eq!(thread.join().unwrap().unwrap_err().message, "told to all");
            }
        });
        assert_eq!(runs.load(Ordering::SeqCst), 2, "one more for the eight");
        // One that panics does not keep the turn.
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = writers.pull(|| panic!("in the middle"));
        }));
        assert!(died.is_err());
        assert!(writers.pull(|| Ok(())).is_ok());
    }

    #[test]
    fn the_system_user_of_a_terminal_is_not_an_agent_name() {
        assert_eq!(given_name(Some("robot"), Some("ana")), Some("robot"));
        assert_eq!(given_name(Some("ana"), Some("ana")), None);
        assert_eq!(given_name(None, Some("ana")), None);
    }

    #[test]
    fn the_contents_are_shared_out_in_pages_that_one_answer_holds() {
        let missing: BTreeMap<String, u64> = (0..2000u64)
            .map(|n| {
                let size = if n % 700 == 0 {
                    BLOB_PAGE + 1
                } else {
                    n * 13 % 9000
                };
                (format!("{n:04}"), size)
            })
            .collect();
        let (alone, pages) = shared_out(missing.clone());
        assert_eq!(alone, [["0000"], ["0700"], ["1400"]]);
        for page in &pages {
            assert!(!page.is_empty() && page.len() <= BLOB_BATCH);
            assert!(page.iter().map(|h| missing[h]).sum::<u64>() <= BLOB_PAGE);
        }
        let all: BTreeSet<&String> = alone.iter().chain(&pages).flatten().collect();
        assert_eq!(all.len(), missing.len());
    }

    #[test]
    fn a_read_without_a_session_says_what_the_refusal_may_be() {
        let replica = Replica {
            url: "https://a.dev".into(),
            project: "demo".into(),
            trunk: None,
        };
        let refused = anonymous_error(&replica, &json!({"code": "Unauthenticated"}));
        assert_eq!(refused.details["reason"], "access");
        for part in ["ya no es público", "se borró", "jig login https://a.dev"] {
            assert!(refused.message.contains(part), "{}", refused.message);
        }
        let busy = anonymous_error(
            &replica,
            &json!({"code": "Busy", "message": "x",
                    "details": {"reason": "rate_limit", "retry_after_s": 7}}),
        );
        assert_eq!(busy.code, ErrorCode::Busy);
        assert!(busy.message.contains("espera 7 s"), "{}", busy.message);
        assert_eq!(
            retry_in(&busy, Duration::from_millis(200)),
            Duration::from_secs(7)
        );
        assert!(read_only_clone(&replica).message.contains("solo lectura"));
    }

    #[test]
    fn a_server_without_verify_status_says_nothing_about_the_trunk() {
        let replica = Replica {
            url: "https://a.dev".into(),
            project: "demo".into(),
            trunk: None,
        };
        let reply = json!({"code": "Unsupported", "message": "x",
            "details": {"reason": "op_not_offered", "op": "verify_status"}});
        let e = server_error(&replica, &reply);
        assert!(not_offered(&e));
        assert_eq!(trunk_of(Err(e)), None);
        let down = trunk_of(Err(offline(&replica, "sin red")));
        assert!(down.is_some_and(|t| t["unknown"].is_string()));
    }

    #[test]
    fn a_server_cannot_name_a_reason_that_is_this_machines() {
        let replica = Replica {
            url: "https://a.dev".into(),
            project: "demo".into(),
            trunk: None,
        };
        for reason in ["access", "offline", "login_revoked", "untrusted_commands"] {
            let e = server_error(
                &replica,
                &json!({"code": "Io", "message": "x", "details": {"reason": reason, "keep": 1}}),
            );
            assert_eq!(e.details, json!({"keep": 1}), "{reason}");
        }
        let e = server_error(
            &replica,
            &json!({"code": "Conflict", "message": "x", "details": {"reason": "merge"}}),
        );
        assert_eq!(e.details["reason"], "merge");
    }

    #[test]
    fn an_answer_without_moved_brings_the_trunk_as_before() {
        let mut answer = json!({"joined": [], "renumbered": [], "regenerated": [],
            "regenerate_pending": [], "moved": [], "changes": {"total": 0, "changes": []}});
        assert!(entered_as_sent(&answer, &[]));
        answer.as_object_mut().unwrap().remove("moved");
        assert!(!entered_as_sent(&answer, &[]));
    }
}

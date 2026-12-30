//! The `land`s of a folder of a copy that could not reach its server, kept in order in
//! `.jig/queue/` and sent by themselves once it answers: by the next order of the copy, or by the
//! minute tick of its `jigd`. Only an order of the folder itself changes files of it.
//!
//! The base of the folder stays where it was: each entry records the tree the folder had after it,
//! and the next `land` measures its draft from the last one. While an entry is the first, it is also
//! the folder's `.jig/pending.json`, so that a jig that knows nothing of the queue sends that very
//! request before anything of its own.

// lang:file

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jig_fs::{WriteOptions, write_atomic};
use jig_runner::remote::has_session;
use jig_types::{Change, ChangeOp, Entry, ErrorCode, Hash, JigError, Manifest, RelPath, tr};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::card::{FolderCard, FolderState};
use crate::project::{FolderCtx, Project};
use crate::replica::{PENDING_FILE, Pending, Replica, applied};
use crate::util::{Result, lock, now_ms};

const DIR: &str = ".jig/queue";
/// Beside the entries: why the queue stopped. What is left of it is draft again.
const STOPPED: &str = "stopped";
/// In the store of a trunk: an empty file for each of its folders with a queue, waiting or stopped.
const INDEX: &str = "land-queues";
/// In the store of a trunk: what became of a folder's queue while its owner was not asking, to be
/// said to it once.
const SAID: &str = "land-queue-said";
/// How long the tick waits to try again a queue that did not go through: from the first to the
/// longest, doubling.
const FIRST_WAIT: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_secs(30 * 60);
/// In the store of a copy: the number of the next entry, never given twice.
const COUNTER: &str = "land-queue-next";

/// One `land` waiting.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Queued {
    number: u64,
    /// The folder's tree with this change and the ones before it.
    tree: Hash,
    /// The id `jig` asked `jigd` with.
    #[serde(default)]
    request: String,
    /// The task it belongs to (`FolderCard::task_started_ms`).
    task_ms: Option<u64>,
    pending: Pending,
}

impl Queued {
    fn label(&self) -> String {
        format!("L{}", self.number)
    }

    fn reason(&self) -> &str {
        let motive = self.pending.args["motive"].as_str().unwrap_or_default();
        motive.lines().next().unwrap_or_default()
    }

    fn view(&self) -> Value {
        let files: Vec<&str> = self.pending.sent.iter().map(|c| c.path.as_str()).collect();
        json!({"local": self.label(), "motive": self.reason(), "files": files})
    }
}

/// What is kept in [`SAID`], with the task it was said to.
#[derive(Serialize, Deserialize)]
struct Kept {
    task_ms: Option<u64>,
    said: Vec<String>,
}

fn read_kept(file: &Path) -> Option<Kept> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// What a project remembers of its queues besides what is on disk.
#[derive(Debug, Default)]
pub(crate) struct Queues {
    /// Whether the index has been completed from the cards.
    listed: AtomicBool,
    /// Whether a round of the tick is sending.
    sending: AtomicBool,
    wait: Mutex<Wait>,
}

#[derive(Debug, Default)]
struct Wait {
    until: Option<Instant>,
    step: Duration,
    /// The last tick got no answer from the server.
    offline: bool,
}

/// A round of the tick: over when dropped, also by a panic.
struct Round(Arc<Project>);

impl Drop for Round {
    fn drop(&mut self) {
        self.0.queues.sending.store(false, Ordering::SeqCst);
    }
}

/// The queue of a folder, read without its lock.
pub(crate) struct Held {
    /// The number of the first entry: the older, the smaller.
    head: u64,
    /// The entries, as `status` lists them.
    pub(crate) view: Vec<Value>,
    /// Why it is not going to be sent by itself, when it is not.
    pub(crate) stopped: Option<String>,
}

/// Why the first entry is too old to be sent by itself, when it is.
fn too_old(folder: &Path, head: &Queued) -> Option<String> {
    let age = modified(&entry_file(folder, head.number))?.elapsed().ok()?;
    if !jig_types::land_answer_forgotten(age) {
        return None;
    }
    let label = head.label();
    let days = age.as_secs() / (24 * 3600);
    Some(
        tr!(es: "{label} lleva {days} días en cola, más de lo que el servidor recuerda: no se envía solo. Mira jig log; después, jig land \"por qué\" desde tu terminal pregunta antes de enviarlo", en: "{label} has been queued for {days} days, longer than the server remembers: it is not sent by itself. Check jig log; then jig land \"why\" from your terminal asks before sending it", label = label, days = days),
    )
}

/// The queue of the folder of `card`, when it has one of the task it has now.
fn held_of(card: &FolderCard) -> Option<Held> {
    if card.state != FolderState::Busy {
        return None;
    }
    let folder = Path::new(&card.path);
    let all = entries(folder).ok()?;
    let head = all.first()?;
    if head.task_ms != card.task_started_ms {
        return None;
    }
    let stopped = match std::fs::read_to_string(folder.join(DIR).join(STOPPED)) {
        Ok(why) => Some(crate::stored::said_again(&why)),
        Err(_) => too_old(folder, head),
    };
    Some(Held {
        head: head.number,
        view: all.iter().map(Queued::view).collect(),
        stopped,
    })
}

/// Whether the copy at `home` has a queue still to be sent by itself, read from the index on disk
/// with no project opened.
pub(crate) fn copy_waits(home: &Path) -> bool {
    let listed = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let waits = |store: PathBuf| {
        listed(store.join(INDEX)).any(|found| {
            (found.file_name().to_str())
                .and_then(|id| FolderCard::load(&store.join("folders"), id).ok())
                .and_then(|card| held_of(&card))
                .is_some_and(|q| q.stopped.is_none())
        })
    };
    listed(home.join("projects"))
        .any(|p| waits(p.path()) || listed(p.path().join("trunks")).any(|t| waits(t.path())))
}

/// What a try to send a queue came to.
#[derive(Default)]
pub(crate) struct Run {
    /// What entered, and what else whoever asked has to know.
    pub(crate) said: Vec<String>,
    /// What stopped it.
    pub(crate) failed: Option<JigError>,
    /// The answer of the last one that entered.
    pub(crate) last: Option<Value>,
}

fn number_of(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix('L')?.strip_suffix(".json")?.parse().ok()
}

fn entry_file(folder: &Path, number: u64) -> PathBuf {
    folder.join(DIR).join(format!("L{number}.json"))
}

/// The entries kept in `folder`, in order. One that cannot be read is an error: skipping it would
/// send the later ones ahead of it.
fn entries(folder: &Path) -> Result<Vec<Queued>> {
    let listed = match std::fs::read_dir(folder.join(DIR)) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut all = Vec::new();
    for found in listed {
        let path = found?.path();
        if number_of(&path).is_some() {
            all.push(serde_json::from_slice::<Queued>(&std::fs::read(path)?)?);
        }
    }
    all.sort_by_key(|q| q.number);
    Ok(all)
}

fn durable() -> WriteOptions {
    WriteOptions {
        mode: 0o644,
        durable: true,
    }
}

fn next_number(root: &Path) -> Result<u64> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = lock(&ONE);
    let file = root.join(COUNTER);
    let number = match std::fs::read_to_string(&file) {
        Ok(text) => text.trim().parse::<u64>().map_err(|_| {
            JigError::corrupt(
                tr!(es: "{} no tiene un número", en: "{} holds no number", file.display()),
            )
            .server_path(&file)
        })?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 1,
        Err(e) => return Err(e.into()),
    };
    write_atomic(&file, (number + 1).to_string().as_bytes(), durable())?;
    Ok(number)
}

fn modified(file: &Path) -> Option<SystemTime> {
    std::fs::metadata(file).and_then(|m| m.modified()).ok()
}

fn set_modified(file: &Path, at: SystemTime) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(file)?
        .set_modified(at)
}

fn before(change: &Change) -> Option<&Entry> {
    match &change.op {
        ChangeOp::Add(_) => None,
        ChangeOp::Modify { from, .. } => Some(from),
        ChangeOp::Delete(e) => Some(e),
    }
}

fn after(change: &Change) -> Option<&Entry> {
    match &change.op {
        ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e),
        ChangeOp::Delete(_) => None,
    }
}

/// Whether two sides of a path are the same file, whatever its mode: the server is sent none.
pub(crate) fn same_file(a: Option<&Entry>, b: Option<&Entry>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.kind == b.kind && a.hash == b.hash,
        _ => false,
    }
}

fn holds(base: &Manifest, sent: &[Change], side: fn(&Change) -> Option<&Entry>) -> bool {
    sent.iter().all(|c| same_file(base.get(&c.path), side(c)))
}

/// Whether the base already has what the whole queue leaves of every path it touches.
fn all_entered(base: &Manifest, all: &[Queued]) -> bool {
    let mut last: BTreeMap<&RelPath, Option<&Entry>> = BTreeMap::new();
    for change in all.iter().flat_map(|q| &q.pending.sent) {
        last.insert(&change.path, after(change));
    }
    last.iter().all(|(path, e)| same_file(base.get(path), *e))
}

impl FolderCtx<'_> {
    fn stopped_file(&self) -> PathBuf {
        self.path().join(DIR).join(STOPPED)
    }

    fn index_file(&self) -> PathBuf {
        self.p.store.dir().join(INDEX).join(&self.card.id)
    }

    /// The `land`s waiting in the folder, of the task it has now.
    pub(crate) fn queue(&self) -> Result<Vec<Queued>> {
        let mut all = entries(&self.path())?;
        if all
            .first()
            .is_some_and(|head| head.task_ms != self.card.task_started_ms)
        {
            all.clear();
        }
        Ok(all)
    }

    /// Why the queue stopped, when it did.
    pub(crate) fn queue_stopped(&self) -> Option<String> {
        std::fs::read_to_string(self.stopped_file()).ok()
    }

    /// Whether there are `land`s that are still going to be sent by themselves.
    pub(crate) fn queue_active(&self) -> Result<bool> {
        Ok(self.queue_stopped().is_none() && !self.queue()?.is_empty())
    }

    /// The `land`s waiting, as `status` lists them.
    pub(crate) fn queue_view(&self) -> Result<Vec<Value>> {
        Ok(self.queue()?.iter().map(Queued::view).collect())
    }

    /// `L1, L2` of the `land`s waiting.
    pub(crate) fn queue_labels(&self) -> Result<Vec<String>> {
        Ok(self.queue()?.iter().map(Queued::label).collect())
    }

    /// Whether no `land` waiting declares `author`.
    pub(crate) fn queue_lacks_author(&self, author: &str) -> Result<bool> {
        let all = self.queue()?;
        Ok(all
            .iter()
            .all(|q| q.pending.args["author"].as_str() != Some(author)))
    }

    /// What the draft of the folder is measured from: the last `land` in the queue, or the base.
    pub(crate) fn draft_base_shared(&self) -> Result<Arc<Manifest>> {
        if self.queue_stopped().is_none() {
            let all = self.queue()?;
            // A jig that does not know the queue may have let its tree be collected.
            if let Some(last) = all.last()
                && let Ok(tree) = self.p.store.manifest_shared(&last.tree)
            {
                return Ok(tree);
            }
        }
        self.base_shared()
    }

    /// [`FolderCtx::draft_base_shared`] as a copy of the caller's own.
    pub(crate) fn draft_base(&self) -> Result<Manifest> {
        Ok((*self.draft_base_shared()?).clone())
    }

    fn queued_answer_of(&self, entry: &Queued) -> Result<Value> {
        Ok(json!({
            "folder": self.card.id,
            "landed": false,
            "queued": true,
            "local": entry.label(),
            "motive": entry.reason(),
            "waiting": self.queue_labels()?,
            "base_tx": self.card.base_tx,
            "tip": self.p.store.tip().0,
        }))
    }

    /// The answer of the `land` `request` when it is waiting in the queue.
    pub(crate) fn queued_answer(&self, request: &str) -> Result<Option<Value>> {
        let all = self.queue()?;
        match all
            .iter()
            .find(|q| !request.is_empty() && q.request == request)
        {
            Some(entry) => self.queued_answer_of(entry).map(Some),
            None => Ok(None),
        }
    }

    /// The answer of a `land` with nothing beyond what is already waiting.
    pub(crate) fn nothing_to_queue(&self) -> Result<Value> {
        Ok(json!({
            "folder": self.card.id,
            "landed": false,
            "queued": true,
            "nothing_to_land": true,
            "waiting": self.queue_labels()?,
            "base_tx": self.card.base_tx,
            "tip": self.p.store.tip().0,
        }))
    }

    /// Puts `pending` at the end of the queue.
    pub(crate) fn enqueue(&mut self, pending: Pending, request: &str) -> Result<Value> {
        if self.queue_stopped().is_some() {
            self.drop_queue()?;
        } else if self.queue()?.is_empty() {
            self.put_queue_aside()?;
        }
        let tree = applied(self.draft_base()?, &pending.sent);
        let hash = self.p.store.put_manifest(&tree)?;
        self.p.store.sync_blobs()?;
        let number = next_number(self.p.store.root_dir())?;
        let entry = Queued {
            number,
            tree: hash,
            request: request.to_string(),
            task_ms: self.card.task_started_ms,
            pending,
        };
        let file = entry_file(&self.path(), number);
        std::fs::create_dir_all(self.path().join(DIR))?;
        // The index first: an entry nobody lists would never be sent by itself.
        std::fs::create_dir_all(self.p.store.dir().join(INDEX))?;
        std::fs::write(self.index_file(), b"")?;
        write_atomic(&file, &serde_json::to_vec(&entry)?, durable())?;
        // It has been waiting since it was first written, when it already was.
        let kept = self.path().join(PENDING_FILE);
        if self
            .read_pending()?
            .is_some_and(|p| p.id == entry.pending.id)
            && let Some(at) = modified(&kept)
        {
            set_modified(&file, at)?;
        }
        self.card.queued.push(hash);
        self.save()?;
        self.queued_answer_of(&entry)
    }

    pub(crate) fn read_pending(&self) -> Result<Option<Pending>> {
        match std::fs::read(self.path().join(PENDING_FILE)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// A `land` left without an answer becomes the first of the queue, so that another can go
    /// behind it. Not one the base moved under since: the queue could not tell what became of it.
    pub(crate) fn queue_waiting(&mut self) -> Result<bool> {
        let Some(pending) = self.read_pending()? else {
            return Ok(false);
        };
        if self.queue_active()? || !holds(&*self.base_shared()?, &pending.sent, before) {
            return Ok(false);
        }
        self.enqueue(pending, "")?;
        Ok(true)
    }

    /// Forgets the queue of the folder: it was sent, it is draft again and landed, or the folder
    /// is being given back.
    pub(crate) fn drop_queue(&mut self) -> Result<()> {
        match std::fs::remove_dir_all(self.path().join(DIR)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let _ = std::fs::remove_file(self.index_file());
        if !self.card.queued.is_empty() {
            self.card.queued.clear();
            self.save()?;
        }
        Ok(())
    }

    /// Once a `land` entered, the entries of a stopped queue are in it.
    pub(crate) fn drop_stopped_queue(&mut self) -> Result<()> {
        if self.queue_stopped().is_some() {
            self.drop_queue()?;
        }
        Ok(())
    }

    /// Sets aside, unsent, what another task left in the folder. Where it went.
    fn put_queue_aside(&mut self) -> Result<Option<PathBuf>> {
        let dir = self.path().join(DIR);
        if entries(&self.path())?.is_empty() {
            return Ok(None);
        }
        let aside = self.path().join(format!("{DIR}.old-{}", now_ms()));
        std::fs::rename(dir, &aside)?;
        self.drop_queue()?;
        Ok(Some(aside))
    }

    /// Stops the queue: what is left of it is draft again, with its reasons kept until it lands.
    pub(crate) fn stop_queue(&mut self, why: &str) -> Result<()> {
        if self.path().join(DIR).is_dir() {
            write_atomic(&self.stopped_file(), why.as_bytes(), durable())?;
            // Listed still: a stopped queue is shown from outside its folder.
            std::fs::create_dir_all(self.p.store.dir().join(INDEX))?;
            std::fs::write(self.index_file(), b"")?;
        }
        Ok(())
    }

    fn pop_queue(&mut self, number: u64, tree: Hash) -> Result<()> {
        std::fs::remove_file(entry_file(&self.path(), number))?;
        if let Some(at) = self.card.queued.iter().position(|h| *h == tree) {
            self.card.queued.remove(at);
        }
        self.save()?;
        if entries(&self.path())?.is_empty() {
            self.drop_queue()?;
        }
        Ok(())
    }

    /// Sends the queue, one `land` after the other, until it is empty or one does not enter.
    pub(crate) fn send_queue(&mut self, replica: &Replica, guarded: bool) -> Result<Run> {
        let mut run = Run::default();
        let mut entered = false;
        while self.queue_stopped().is_none() {
            let all = entries(&self.path())?;
            let Some(head) = all.first() else {
                break;
            };
            let label = head.label();
            if head.task_ms != self.card.task_started_ms {
                if let Some(aside) = self.put_queue_aside()? {
                    let aside = aside.display();
                    run.said.push(tr!(es: "la cola de esta carpeta era de una tarea anterior: no se envió, quedó en {aside}", en: "the queue in this folder was from an earlier task: it was not sent, it was left in {aside}"));
                }
                break;
            }
            let waiting = self.read_pending()?;
            let base = self.base_shared()?;
            let other = waiting.as_ref().is_some_and(|p| p.id != head.pending.id);
            // A jig that does not know the queue may have sent some of it, or moved the base.
            if other || !holds(&base, &head.pending.sent, before) {
                if !other && holds(&base, &head.pending.sent, after) {
                    self.pop_queue(head.number, head.tree)?;
                    continue;
                }
                if !other && all_entered(&base, &all) {
                    self.forget_pending();
                    self.drop_queue()?;
                    run.said.push(tr!(es: "lo que había en cola desde {label} ya estaba en el tronco", en: "what was queued from {label} on was already in the trunk"));
                    break;
                }
                let why = tr!(es: "{label}: otra versión de jig cambió la carpeta mientras había cola. No se envió nada más: lo que no haya entrado sigue como borrador (mira jig log y jig status; jig land \"por qué\" lo mete)", en: "{label}: another version of jig changed the folder while there was a queue. Nothing else was sent: what has not landed stays as a draft (see jig log and jig status; jig land \"why\" lands it)");
                if !other {
                    self.forget_pending();
                }
                self.stop_queue(&why)?;
                run.failed = Some(
                    JigError::new(ErrorCode::Conflict, why)
                        .with_details(json!({"reason": "queue_stale", "local": label})),
                );
                break;
            }
            let file = self.path().join(PENDING_FILE);
            if waiting.is_none() {
                write_atomic(&file, &serde_json::to_vec(&head.pending)?, durable())?;
                if let Some(at) = modified(&entry_file(&self.path(), head.number)) {
                    set_modified(&file, at)?;
                }
            }
            let age = modified(&file).and_then(|at| at.elapsed().ok());
            if let Some(age) = age
                && jig_types::land_answer_forgotten(age)
            {
                let days = age.as_secs() / (24 * 3600);
                run.failed = Some(
                    JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "{label} lleva {days} días en cola, más de lo que el servidor recuerda: si ya había entrado, enviarlo otra vez podría repetir líneas. No se ha enviado. Mira jig log; después, jig land \"por qué\" desde tu terminal pregunta antes de enviarlo", en: "{label} has been queued for {days} days, longer than the server remembers: if it had already landed, sending it again could repeat lines. It was not sent. Check jig log; then jig land \"why\" from your terminal asks before sending it"),
                    )
                    .with_details(json!({"reason": "pending_old", "days": days, "local": label}))
                    .with_next("jig log"),
                );
                break;
            }
            let mut pending = head.pending.clone();
            if guarded {
                pending.args["clobber_guard"] = json!(true);
            }
            match self.send(replica, &pending, true) {
                Ok(answer) if answer["pending"] == true => {
                    let id = answer["approval"]["id"]
                        .as_str()
                        .or_else(|| answer["approval"].as_str())
                        .unwrap_or_default()
                        .to_string();
                    run.said.push(tr!(es: "{label} quedó pendiente de aprobación {id} (jig approvals)", en: "{label} is pending approval {id} (jig approvals)"));
                    let more = all.len() > 1;
                    self.pop_queue(head.number, head.tree)?;
                    if more {
                        let why = tr!(es: "{label} espera una aprobación: lo que iba detrás no se envió y sigue como borrador", en: "{label} is waiting for an approval: what came after it was not sent and stays as a draft");
                        self.stop_queue(&why)?;
                        run.said.push(why);
                    }
                    break;
                }
                Ok(answer) => {
                    entered = true;
                    let tx = answer["tx"].as_u64().unwrap_or(0);
                    let reason = head.reason();
                    run.said.push(tr!(es: "{label} entró como @{tx} ({reason})", en: "{label} landed as @{tx} ({reason})"));
                    self.pop_queue(head.number, head.tree)?;
                    run.last = Some(answer);
                }
                Err(mut e) => {
                    e.message = format!("{label}: {}", e.message);
                    if let Some(details) = e.details.as_object_mut() {
                        details.insert("local".into(), json!(label));
                    }
                    run.failed = Some(e);
                    break;
                }
            }
        }
        // The folder is brought up only once nothing is left to send. A send that is not an order of
        // this folder brings only the copy: the folder keeps its base, and its next order brings the
        // trunk.
        if entered && self.leave_files {
            // Without it, `sync` waits until the copy holds what was landed (`landed_tx`).
            let _ = self.p.pull();
        } else if entered && self.queue()?.is_empty() {
            let brought = self
                .p
                .pull()
                .and_then(|()| self.sync_inner("land").map(drop));
            match brought {
                // The folder is no longer behind, whatever it was when that one entered.
                Ok(()) => {
                    if let Some(last) = run.last.as_mut().and_then(Value::as_object_mut) {
                        last.remove("base_tx");
                    }
                }
                Err(e) => run.said.push(tr!(es: "no se pudo traer el tronco ({}): jig sync", en: "the trunk could not be fetched ({}): jig sync", e.message)),
            }
        }
        Ok(run)
    }

    /// Keeps what `run` has to say for the folder's next order, when its owner is not the one
    /// asking now.
    pub(crate) fn keep_said(&self, run: &Run) -> Result<()> {
        let mut said = run.said.clone();
        // A failure that leaves the queue waiting is tried again, and is not news.
        if let Some(e) = run
            .failed
            .as_ref()
            .filter(|_| self.queue_stopped().is_some())
        {
            said.push(e.message.clone());
            if self.leave_files && e.details["reason"] == "merge" {
                said.push(tr!(es: "la cola se paró sin marcar nada en la carpeta: jig sync trae el tronco y marca el choque", en: "the queue stopped without marking anything in the folder: jig sync brings the trunk and marks the clash"));
            }
        }
        if said.is_empty() {
            return Ok(());
        }
        let dir = self.p.store.dir().join(SAID);
        let file = dir.join(&self.card.id);
        let task_ms = self.card.task_started_ms;
        let mut kept = read_kept(&file)
            .filter(|k| k.task_ms == task_ms)
            .unwrap_or(Kept {
                task_ms,
                said: Vec::new(),
            });
        kept.said.append(&mut said);
        std::fs::create_dir_all(&dir)?;
        write_atomic(&file, &serde_json::to_vec(&kept)?, durable())?;
        Ok(())
    }

    /// `sync` is not done with a queue: a base moved ahead would take back what is waiting.
    pub(crate) fn refuse_sync_with_queue(&self) -> Result<()> {
        if !self.queue_active()? {
            return Ok(());
        }
        let waiting = self.queue_labels()?.join(", ");
        Err(JigError::new(
            ErrorCode::Unavailable,
            tr!(es: "hay lands en cola ({waiting}): la carpeta no se pone al día hasta que entren; se envían solos al volver la conexión", en: "there are queued lands ({waiting}): the folder is not brought up to date until they land; they are sent by themselves once the connection is back"),
        )
        .with_details(json!({"reason": "queued"}))
        .with_next("jig status"))
    }
}

impl Project {
    /// The folders with a queue, waiting or stopped, from the index of the store.
    fn queued_folders(&self) -> Vec<String> {
        let index = self.store.dir().join(INDEX);
        // Once: a queue that stopped under a `jigd` that did not keep those listed.
        if !self.queues.listed.swap(true, Ordering::SeqCst) {
            for card in self.list_cards().unwrap_or_default() {
                if card.state == FolderState::Busy && !card.queued.is_empty() {
                    let _ = std::fs::create_dir_all(&index)
                        .and_then(|()| std::fs::write(index.join(&card.id), b""));
                }
            }
        }
        std::fs::read_dir(index)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|found| found.file_name().into_string().ok())
            .collect()
    }

    /// The queue of the folder of `card`. Every file of it is written whole, so no lock is needed.
    pub(crate) fn queue_of(&self, card: &FolderCard) -> Option<Held> {
        held_of(card)
    }

    /// The folders whose queue is still to be sent by itself, oldest first.
    fn sendable_queues(&self) -> Vec<(u64, String)> {
        let mut order: Vec<(u64, String)> = self
            .queued_folders()
            .into_iter()
            .filter_map(|folder| {
                let card = FolderCard::load(&self.cards_dir(), &folder).ok()?;
                // A write left half done is for an order of the folder to finish.
                if card.pending.is_some() {
                    return None;
                }
                let held = self.queue_of(&card)?;
                held.stopped.is_none().then_some((held.head, folder))
            })
            .collect();
        order.sort();
        order
    }

    /// How many folders of this trunk hold changes that only a person can get in now.
    fn stopped_queues(&self) -> usize {
        if self.replica().is_none() {
            return 0;
        }
        self.queued_folders()
            .iter()
            .filter_map(|folder| FolderCard::load(&self.cards_dir(), folder).ok())
            .filter(|card| self.queue_of(card).is_some_and(|q| q.stopped.is_some()))
            .count()
    }

    /// [`Project::stopped_queues`] over every trunk of the project.
    pub(crate) fn family_stopped_queues(&self) -> usize {
        (self.family.names().iter())
            .filter_map(|trunk| self.family.get(trunk))
            .map(|p| p.stopped_queues())
            .sum()
    }

    /// The one line `status` and `start` say while some folder of the copy has a stopped queue.
    pub(crate) fn stopped_queues_line(&self) -> Option<String> {
        match self.family_stopped_queues() {
            0 => None,
            1 => Some(
                tr!(es: "1 carpeta tiene cambios que no entraron: jig folders", en: "1 folder has changes that did not land: jig folders"),
            ),
            n => Some(
                tr!(es: "{n} carpetas tienen cambios que no entraron: jig folders", en: "{n} folders have changes that did not land: jig folders", n = n),
            ),
        }
    }

    /// Whether this project has something its `jigd` must stay to send.
    pub(crate) fn holds_jigd(&self) -> bool {
        self.queues.sending.load(Ordering::SeqCst)
            || (self.replica().is_some()
                && has_session(&self.home)
                && !self.sendable_queues().is_empty())
    }

    /// The tick's turn at the queues of a copy with a session; `answered` says its server did. A
    /// round goes apart, so that a slow send holds nothing else; one that fails is tried again
    /// later and later, until the server stops answering and answers again.
    pub(crate) fn queues_tick(self: &Arc<Self>, answered: bool) {
        let mut wait = lock(&self.queues.wait);
        if !answered {
            wait.offline = true;
            return;
        }
        if wait.offline {
            *wait = Wait::default();
        }
        if wait.until.is_some_and(|at| Instant::now() < at) {
            return;
        }
        if self.sendable_queues().is_empty() {
            *wait = Wait::default();
            return;
        }
        if self.queues.sending.swap(true, Ordering::SeqCst) {
            return;
        }
        drop(wait);
        let round = Round(Arc::clone(self));
        let _ = std::thread::Builder::new()
            .name("jig-queue".into())
            .spawn(move || {
                let round = round;
                let again = round.0.send_round();
                let mut wait = lock(&round.0.queues.wait);
                if again {
                    wait.step = (wait.step * 2).clamp(FIRST_WAIT, LONGEST_WAIT);
                    // A little short, so that the tick of that minute is not missed.
                    wait.until = Some(Instant::now() + wait.step - Duration::from_secs(5));
                } else {
                    *wait = Wait::default();
                }
            });
    }

    /// Sends what waits, leaving the files of the folders alone. Whether something has to be tried
    /// again.
    fn send_round(&self) -> bool {
        let Some(replica) = self.replica() else {
            return false;
        };
        let mut again = false;
        for (_, folder) in self.sendable_queues() {
            if self.is_retired() {
                break;
            }
            // A folder an order holds is being sent, or worked on: the next tick sees to it.
            let sent = self.try_with_folder(&folder, |ctx| {
                ctx.leave_files = true;
                let run = ctx.send_queue(&replica, false)?;
                ctx.keep_said(&run)?;
                let gone = (run.failed.as_ref()).is_some_and(|e| {
                    matches!(e.details["reason"].as_str(), Some("offline" | "access"))
                });
                Ok((run.failed.is_some() && ctx.queue_active()?, gone))
            });
            match sent {
                Some(Ok((failed, gone))) => {
                    again |= failed;
                    if gone {
                        break;
                    }
                }
                Some(Err(_)) => again = true,
                None => {}
            }
        }
        again
    }

    /// What was kept for the folder's owner, to be said now and not again.
    pub(crate) fn take_said(&self, folder: &str, caller: Option<&str>) -> Vec<String> {
        let file = self.store.dir().join(SAID).join(folder);
        if !file.is_file() {
            return Vec::new();
        }
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            let kept = read_kept(&file);
            std::fs::remove_file(&file)?;
            Ok(kept
                .filter(|k| k.task_ms == ctx.card.task_started_ms)
                .map(|k| k.said)
                .unwrap_or_default())
        })
        .unwrap_or_default()
        .iter()
        .map(|said| crate::stored::said_again(said))
        .collect()
    }

    /// Sends the queues of the folders of this copy (but `except`), oldest first, each on its own:
    /// one that is stuck does not hold the others. The order asking is one of the folder `asker`:
    /// no file of any other folder is changed, and those are told at their next order too. Returns
    /// what to tell whoever asked.
    pub(crate) fn send_queues(&self, except: Option<&str>, asker: Option<&str>) -> Vec<String> {
        let Some(replica) = self.replica() else {
            return Vec::new();
        };
        let index = self.store.dir().join(INDEX);
        let mut order: Vec<(u64, String)> = std::fs::read_dir(&index)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|found| found.file_name().into_string().ok())
            .filter(|folder| Some(folder.as_str()) != except)
            .filter_map(|folder| {
                let card = FolderCard::load(&self.cards_dir(), &folder).ok();
                let head = card.filter(|c| c.state == FolderState::Busy).and_then(|c| {
                    let all = entries(Path::new(&c.path)).ok()?;
                    all.first().map(|q| q.number)
                });
                if head.is_none() {
                    let _ = std::fs::remove_file(index.join(&folder));
                }
                // A stopped one stays listed and has nothing to send. A write left half done in
                // another folder is for an order of that folder to finish.
                head.filter(|_| {
                    let card = FolderCard::load(&self.cards_dir(), &folder).ok();
                    !card.is_some_and(|c| {
                        Path::new(&c.path).join(DIR).join(STOPPED).is_file()
                            || (c.pending.is_some() && asker != Some(folder.as_str()))
                    })
                })
                .map(|n| (n, folder))
            })
            .collect();
        if order.is_empty() {
            return Vec::new();
        }
        order.sort();
        // With something to send, a failure of a moment ago does not count: the network may be back.
        jig_runner::remote::forget_unreachable();
        // One small request tells whether there is a server to send to.
        if let Err(e) = self.pull_if_moved() {
            return match e.details["reason"] == "access" {
                true => vec![e.message],
                false => Vec::new(),
            };
        }
        let mut said = Vec::new();
        for (_, folder) in order {
            let sent = self.with_folder(&folder, |ctx| {
                // Another folder's order sends it as the tick does.
                ctx.leave_files = asker != Some(ctx.card.id.as_str());
                let run = ctx.send_queue(&replica, false)?;
                // The answer of an order of the folder says it anyway.
                if ctx.leave_files {
                    let _ = ctx.keep_said(&run);
                }
                Ok(run)
            });
            match sent {
                Ok(run) => {
                    said.extend(run.said);
                    if let Some(e) = run.failed {
                        let gone =
                            matches!(e.details["reason"].as_str(), Some("offline" | "access"));
                        said.push(format!("{folder}: {}", e.message));
                        if gone {
                            break;
                        }
                    }
                }
                Err(e) => said.push(format!("{folder}: {}", e.message)),
            }
        }
        said
    }
}

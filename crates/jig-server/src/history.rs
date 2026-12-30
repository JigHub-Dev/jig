//! `history_base` and `history_apply`: the history of a repository whose Git the client ran
//! (`docs/diseno/GIT-EN-CLIENTE.md`). Nothing here runs `git`.

use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::TryLockError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_git::{Header, IDENT_EMAIL_MAX, IDENT_NAME_MAX, MAX_TOKEN_BYTES, Raw};
use jig_store::Store;
use jig_types::{Author, ChangeOp, ErrorCode, Hash, JigError, RelPath, Spellings, TxId};
use ring::digest;
use serde_json::{Value, json};

use crate::config::ProjectConfig;
use crate::gc::Pinned;
use crate::gitbridge::{Build, How, safe_path};
use crate::gitupload::{Source, Tracked, hashes_of, uploader};
use crate::landfilter::{ImportScreen, Offered, arriving_scan, check_deadline};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::server::Server;
use crate::uploads::Part;
use crate::util::{Args, Result};
use jig_core::review::{Finder, effective_scan};

/// What screening the offered files answers.
type Screened = (Vec<Value>, Vec<Value>, Vec<Value>, bool);

#[path = "history_pack.rs"]
mod pack;
#[path = "history_push.rs"]
mod push;
#[path = "history_staging.rs"]
mod staging;
pub(crate) use pack::{PACK_MAX_BYTES, framed};
// The reading side of `trunk_history`: a copy that brings the history down.
pub(crate) use pack::parse as unframe;
pub(crate) use push::{only_receives, receive_only};

/// Commits `history_base` takes in one question.
const ASKED_MAX: usize = 2000;
/// The changes only jig has that `history_base` lists.
const ONLY_LISTED: usize = 100;
/// The most bytes of the `jig.toml` of a history that are read for its filter.
const MAX_CONFIG_BYTES: u64 = 1 << 20;
/// Loose manifest records from which a new project's are packed: fewer are not worth a pack.
const PACK_RECORDS: usize = 64;

#[cfg(test)]
thread_local! {
    /// How many times an import on this thread wrote its pack again.
    static REWRITTEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The mode Git gives a folder inside a tree.
const DIR: &str = "40000";

fn refused(code: ErrorCode, reason: &str, message: impl Into<String>) -> JigError {
    JigError::new(code, message).with_details(json!({ "reason": reason }))
}

fn bad_object(message: impl Into<String>) -> JigError {
    refused(ErrorCode::InvalidArgument, "bad_object", message)
}

// lang:begin
pub(crate) fn non_fast_forward(tip: TxId) -> JigError {
    refused(
        ErrorCode::Conflict,
        "non_fast_forward",
        tr!(es: "lo subido no es un avance directo del tronco (llega a @{}): trae el tronco, combina y vuelve a subir", en: "what you uploaded is not a direct advance of the trunk (it is at @{}): bring the trunk, combine and upload again", tip.0),
    )
}
// lang:end

/// The object name Git gives `bytes`, with SHA-1 or, for names of 64 characters, SHA-256.
fn object_name(kind: &str, bytes: &[u8], length: usize) -> String {
    let algorithm = match length {
        64 => &digest::SHA256,
        _ => &digest::SHA1_FOR_LEGACY_USE_ONLY,
    };
    let mut context = digest::Context::new(algorithm);
    context.update(format!("{kind} {}\0", bytes.len()).as_bytes());
    context.update(bytes);
    hex(context.finish().as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Where history uploads wait, one folder per identity and project. Project names do not start
/// with a dot and neither does this folder's parent's use by a project.
pub(crate) const ROOMS: &str = ".history";
/// Seconds a room nothing was sent to or asked of is kept (`[intake] history_upload_ttl_s`). It
/// belongs to who uploads and the project, not to a token: a new one goes on where the upload was.
static ROOM_TTL_S: AtomicU64 = AtomicU64::new(86_400);

pub(crate) fn set_room_ttl(seconds: u64) {
    ROOM_TTL_S.store(seconds, Ordering::Relaxed);
}
/// The identities that sent or asked for something of each room.
static HOLDERS: LazyLock<Mutex<HashMap<PathBuf, HashSet<String>>>> =
    LazyLock::new(Default::default);
/// Why a room was taken away, for who comes back for what was in it.
static GONE: LazyLock<Mutex<HashMap<PathBuf, &'static str>>> = LazyLock::new(Default::default);

fn drop_room(room: &Path, why: &'static str) {
    let writer = crate::uploads::writer_of(room);
    let _one = lock(&writer);
    staging::forget(room);
    if std::fs::remove_dir_all(room).is_ok() {
        lock(&GONE).insert(room.to_path_buf(), why);
        crate::upload_events::ended(room, why, 0);
    }
    lock(&SIZES).remove(room);
    lock(&HOLDERS).remove(room);
    lock(&WANTED).retain(|file, _| !file.starts_with(room));
}

/// Takes away what `sub` had under way: it lost its access.
pub(crate) fn drop_uploads_of(home: &Path, sub: &str) {
    let rooms: Vec<PathBuf> = (lock(&HOLDERS).iter())
        .filter(|(room, holders)| room.starts_with(home) && holders.contains(sub))
        .map(|(room, _)| room.clone())
        .collect();
    for room in rooms {
        drop_room(&room, "revoked");
    }
}

/// Takes away what was under way for the project `name`: it takes no writes now.
pub(crate) fn drop_uploads_to(home: &Path, name: &str) {
    for room in rooms_of(home, name).collect::<Vec<_>>() {
        drop_room(&room, "frozen");
    }
}

/// Takes away what was under way for the project `name`: it was deleted.
pub(crate) fn drop_uploads_of_deleted(home: &Path, name: &str) {
    for room in rooms_of(home, name).collect::<Vec<_>>() {
        drop_room(&room, "deleted");
    }
}

/// The room is in use by who asks: its time starts again.
fn in_use(room: &Path, args: &Args<'_>) {
    let Ok(dir) = std::fs::File::open(room) else {
        return;
    };
    let _ = dir.set_modified(std::time::SystemTime::now());
    lock(&GONE).remove(room);
    if let Some(caller) = crate::caller::of(args) {
        lock(&HOLDERS)
            .entry(room.to_path_buf())
            .or_default()
            .insert(caller.id);
    }
}
fn rooms(home: &Path) -> PathBuf {
    home.join("uploads").join(ROOMS)
}

fn room_of(home: &Path, owner: &str, name: &str) -> PathBuf {
    rooms(home).join(format!("{owner}.{name}"))
}

/// How many uploads under way count on each content waiting in a room: each asks which the server
/// lacks before it applies, and only the last one to use a content takes it away.
static WANTED: LazyLock<Mutex<HashMap<PathBuf, u32>>> = LazyLock::new(Default::default);

/// Bytes and objects of each room, so that a part does not list every file before it.
static SIZES: LazyLock<Mutex<HashMap<PathBuf, (u64, usize)>>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn size_of(room: &Path) -> (u64, usize) {
    if let Some(known) = lock(&SIZES).get(room) {
        return *known;
    }
    let mut size = (0, 0);
    for entry in std::fs::read_dir(room).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let objects = match entry.file_name() == staging::LOG {
            true => staging::of(room).objects(),
            false => 1,
        };
        size = (size.0 + meta.len(), size.1 + objects);
    }
    lock(&SIZES).insert(room.to_path_buf(), size);
    size
}

/// What waits in all the rooms of the identity of a request.
pub(crate) fn owner_waiting_bytes(home: &Path, args: &Args<'_>) -> u64 {
    let prefix = format!("{}.", uploader(args));
    std::fs::read_dir(rooms(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .map(|e| size_of(&e.path()).0)
        .sum()
}

/// Drops the rooms not used for `ROOM_TTL_S`.
fn sweep_rooms(home: &Path) {
    let keep = Duration::from_secs(ROOM_TTL_S.load(Ordering::Relaxed));
    for entry in std::fs::read_dir(rooms(home))
        .into_iter()
        .flatten()
        .flatten()
    {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > keep);
        if old {
            drop_room(&entry.path(), "expired");
        }
    }
}

/// Every room of the project `name`.
fn rooms_of(home: &Path, name: &str) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(rooms(home))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(move |p| {
            p.file_name()
                .and_then(|f| f.to_str())
                .and_then(|f| f.split_once('.'))
                .is_some_and(|(_, project)| project == name)
        })
}

/// What the history uploads of the project `name` take.
pub(crate) fn waiting_bytes(home: &Path, name: &str) -> u64 {
    sweep_rooms(home);
    rooms_of(home, name).map(|room| size_of(&room).0).sum()
}

/// Removes `hashes` from `room`, and the room once nothing is left in it.
fn clear(room: &Path, hashes: &[Hash]) {
    let writer = crate::uploads::writer_of(room);
    let _one = lock(&writer);
    let mut wanted = lock(&WANTED);
    // A history may name a content twice; an upload asks for it once.
    let mut done = Vec::new();
    for hash in hashes.iter().collect::<HashSet<_>>() {
        let file = room.join(hash.to_hex());
        match wanted.get_mut(&file) {
            Some(others) if *others > 1 => *others -= 1,
            _ => {
                wanted.remove(&file);
                let _ = std::fs::remove_file(file);
                done.push(*hash);
            }
        }
    }
    // The one file of everything that waits goes once, when nothing in it waits any more.
    if staging::of(room).release(&done) {
        let _ = std::fs::remove_file(room.join(staging::LOG));
        staging::forget(room);
    }
    drop(wanted);
    let _ = std::fs::remove_dir(room);
    lock(&SIZES).remove(room);
}

/// Takes away what a refused history brought. The whole room, unless another upload under way is
/// waiting for something in it.
fn discard(room: &Path, named: &[Hash], why: &'static str) {
    let mine: HashSet<PathBuf> = named.iter().map(|h| room.join(h.to_hex())).collect();
    let others = why == "refused"
        && (lock(&WANTED).iter())
            .any(|(file, n)| file.starts_with(room) && (*n > 1 || !mine.contains(file)));
    match others {
        true => clear(room, named),
        false => drop_room(room, why),
    }
}

/// An uploaded content: in the store, or waiting in `room`. Both are checked.
fn uploaded(store: &Store, room: &Path, hash: &Hash) -> Result<Vec<u8>> {
    if store.blobs().contains(hash) {
        return store.blobs().read_verified(hash);
    }
    match pack::waiting_content(Some(store), room, hash, u8::MAX)? {
        Some((bytes, _)) => Ok(bytes),
        None => Err(
            refused(ErrorCode::NotFound, "unknown_blob", missing_because(room))
                .with_details(json!({"reason": "unknown_blob", "missing": [hash.to_hex()]})),
        ),
    }
}

// lang:begin
fn missing_because(room: &Path) -> &'static str {
    match lock(&GONE).get(room) {
        Some(&"expired") => {
            msg!(es: "la subida caducó (se guarda 24 h sin uso): súbela de nuevo con history_put y repite", en: "the upload expired (it is kept 24 h without use): upload it again with history_put and retry").get()
        }
        Some(&"revoked") => msg!(es: "la subida se canceló por revocación: súbela de nuevo con history_put", en: "the upload was cancelled by a revocation: upload it again with history_put").get(),
        Some(&"frozen") => {
            msg!(es: "la subida se canceló porque el proyecto quedó congelado: súbela de nuevo cuando se abra", en: "the upload was cancelled because the project was frozen: upload it again when it opens").get()
        }
        _ => {
            msg!(es: "el servidor no tiene un contenido que la subida nombra: súbelo con history_put y repite", en: "the server does not have a content the upload names: upload it with history_put and retry").get()
        }
    }
}
// lang:end

/// A commit object, read from its bytes.
struct Commit {
    tree: String,
    parents: Vec<String>,
    header: Header,
}

// lang:begin
fn identity(value: &str) -> Result<String> {
    let name_email = value.rsplit_once('>').map_or(value, |(head, _)| head);
    let (name, email) = name_email.split_once('<').unwrap_or((name_email, ""));
    if name.trim_end().chars().count() > IDENT_NAME_MAX || email.chars().count() > IDENT_EMAIL_MAX {
        return Err(JigError::invalid(
            tr!(es: "un autor o confirmador pasa de {IDENT_NAME_MAX} caracteres de nombre o {IDENT_EMAIL_MAX} de correo", en: "an author or committer is over {IDENT_NAME_MAX} characters of name or {IDENT_EMAIL_MAX} of email"),
        ));
    }
    Ok(value.to_string())
}

fn parse_commit(bytes: &[u8]) -> Result<Commit> {
    let unreadable = || {
        bad_object(
            tr!(es: "un commit subido no se puede leer", en: "an uploaded commit cannot be read"),
        )
    };
    let split = bytes.windows(2).position(|w| w == b"\n\n");
    let (head, message) = match split {
        Some(at) => (&bytes[..at], &bytes[at + 2..]),
        None => (bytes, &bytes[..0]),
    };
    let head = String::from_utf8_lossy(head);
    let mut tree = None;
    let mut parents = Vec::new();
    let mut author = None;
    let mut committer = None;
    for line in head.lines() {
        match line.split_once(' ') {
            Some(("tree", id)) => tree = Some(id.to_string()),
            Some(("parent", id)) => parents.push(id.to_string()),
            Some(("author", who)) => author = Some(identity(who)?),
            Some(("committer", who)) => committer = Some(identity(who)?),
            _ => {}
        }
    }
    let tree = tree
        .filter(|t| matches!(t.len(), 40 | 64))
        .ok_or_else(unreadable)?;
    if message.len() > MAX_TOKEN_BYTES {
        return Err(JigError::invalid(
            tr!(es: "un commit tiene un mensaje de más de {MAX_TOKEN_BYTES} bytes: acórtalo", en: "a commit has a message of more than {MAX_TOKEN_BYTES} bytes: shorten it"),
        ));
    }
    let header = Header {
        sha: object_name("commit", bytes, tree.len()),
        author: author.ok_or_else(unreadable)?,
        committer: committer.ok_or_else(unreadable)?,
        message: String::from_utf8_lossy(message).into_owned(),
        ..Header::default()
    };
    Ok(Commit {
        tree,
        parents,
        header,
    })
}

/// A tree mode as Git reads it: old histories pad a folder's (`040000`) and hold file modes such as
/// `100664`. What is not a folder, a file or a link stays as written, to be judged by the checks.
fn canon_mode(mode: &str) -> &str {
    let Ok(bits) = u32::from_str_radix(mode, 8) else {
        return mode;
    };
    match bits & 0o170000 {
        0o040000 => DIR,
        0o100000 if bits & 0o100 != 0 => "100755",
        0o100000 => "100644",
        0o120000 => "120000",
        0o160000 => "160000",
        _ => mode,
    }
}

/// The entries of a tree object: name to mode and object name.
fn parse_tree(mut bytes: &[u8], length: usize) -> Result<BTreeMap<String, (String, String)>> {
    let unreadable = || {
        bad_object(
            tr!(es: "un árbol subido no se puede leer", en: "an uploaded tree cannot be read"),
        )
    };
    let raw_length = length / 2;
    let mut entries = BTreeMap::new();
    while !bytes.is_empty() {
        let space = bytes
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(unreadable)?;
        let nul = bytes.iter().position(|b| *b == 0).ok_or_else(unreadable)?;
        if nul < space || bytes.len() < nul + 1 + raw_length {
            return Err(unreadable());
        }
        let mode = std::str::from_utf8(&bytes[..space]).map_err(|_| unreadable())?;
        let name = std::str::from_utf8(&bytes[space + 1..nul]).map_err(|_| {
            JigError::invalid(
                tr!(es: "una ruta del árbol no es UTF-8", en: "a tree path is not UTF-8"),
            )
        })?;
        if matches!(name, "" | "." | "..") || name.contains('/') {
            return Err(bad_object(
                tr!(es: "{name:?}: nombre de árbol no permitido", en: "{name:?}: tree name not allowed"),
            ));
        }
        let id = hex(&bytes[nul + 1..nul + 1 + raw_length]);
        if entries
            .insert(name.to_string(), (canon_mode(mode).to_string(), id))
            .is_some()
        {
            return Err(bad_object(
                tr!(es: "{name}: repetido en un árbol", en: "{name}: repeated in a tree"),
            ));
        }
        bytes = &bytes[nul + 1 + raw_length..];
    }
    Ok(entries)
}
// lang:end

/// The commits of a history file, whose objects were uploaded.
struct Converted<'a> {
    store: &'a Store,
    room: PathBuf,
    /// Object name of a tree to the content uploaded for it: a long history has more trees than
    /// it is worth holding.
    trees: HashMap<String, Hash>,
    /// Object name of a file to the content uploaded for it.
    blobs: HashMap<String, Hash>,
    /// Commit object name to its tree and the one before it.
    steps: HashMap<String, (Option<String>, String)>,
}

impl Converted<'_> {
    // lang:begin
    fn tree(&self, id: Option<&str>) -> Result<BTreeMap<String, (String, String)>> {
        let Some(id) = id else {
            return Ok(BTreeMap::new());
        };
        match self.trees.get(id) {
            Some(hash) => parse_tree(&uploaded(self.store, &self.room, hash)?, id.len()),
            None if object_name("tree", b"", id.len()) == id => Ok(BTreeMap::new()),
            None => Err(bad_object(
                tr!(es: "falta el árbol {id} en la subida", en: "tree {id} is missing from the upload"),
            )),
        }
    }

    /// What differs between two trees. `budget` bounds the entries looked at.
    fn compare(
        &self,
        old: Option<&str>,
        new: Option<&str>,
        prefix: &str,
        budget: &mut usize,
        out: &mut Vec<Raw>,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let old = self.tree(old)?;
        let new = self.tree(new)?;
        let names: std::collections::BTreeSet<&String> = old.keys().chain(new.keys()).collect();
        for name in names {
            let (before, after) = (old.get(name), new.get(name));
            if before == after {
                continue;
            }
            *budget = budget.checked_sub(1).ok_or_else(|| {
                JigError::invalid(tr!(es: "la subida cambia demasiados archivos de una vez", en: "the upload changes too many files at once"))
                    .with_details(json!({"reason": "too_large"}))
            })?;
            let path = format!("{prefix}{name}");
            if path.len() > 4096 {
                return Err(bad_object(
                    tr!(es: "una ruta del árbol es demasiado larga", en: "a tree path is too long"),
                ));
            }
            let folder =
                |e: Option<&(String, String)>| e.filter(|e| e.0 == DIR).map(|e| e.1.clone());
            let file = |e: Option<&(String, String)>| e.filter(|e| e.0 != DIR).cloned();
            let (was, is) = (file(before), file(after));
            if was.is_some() && is.is_none() {
                out.push(Raw {
                    old_mode: was.as_ref().map(|e| e.0.clone()).unwrap_or_default(),
                    new_mode: "000000".into(),
                    new_sha: String::new(),
                    status: b'D',
                    path: path.clone(),
                });
            }
            let (from, to) = (folder(before), folder(after));
            if from.is_some() || to.is_some() {
                self.compare(
                    from.as_deref(),
                    to.as_deref(),
                    &format!("{path}/"),
                    budget,
                    out,
                )?;
            }
            if let Some((mode, id)) = is {
                out.push(Raw {
                    old_mode: was.map_or_else(|| "000000".into(), |e| e.0),
                    new_mode: mode,
                    new_sha: id,
                    status: b'M',
                    path,
                });
            }
        }
        Ok(())
    }
    // lang:end
}

impl Source for Converted<'_> {
    fn config_of(&mut self, head: &Header) -> Result<Option<ProjectConfig>> {
        match self.steps.get(&head.sha).map(|(_, tree)| tree.clone()) {
            Some(tree) => self.config(&tree),
            None => Ok(None),
        }
    }

    fn leaves_out_secrets(&self) -> bool {
        true
    }

    // lang:begin
    fn changes(&mut self, commit: &Header, max: usize) -> Result<Vec<Raw>> {
        let (old, new) = &self.steps[&commit.sha];
        let mut budget = max.saturating_mul(4);
        let mut out = Vec::new();
        self.compare(old.as_deref(), Some(new), "", &mut budget, &mut out)?;
        if out.len() > max {
            return Err(JigError::invalid(tr!(es: "un commit cambia {} archivos y entran como mucho {max}", en: "a commit changes {} files and at most {max} can land", out.len()))
            .with_details(json!({"reason": "too_large", "max": max})));
        }
        Ok(out)
    }

    fn content(&mut self, oid: &str) -> Result<(Hash, u64)> {
        let hash = self
            .blobs
            .get(oid)
            .ok_or_else(|| bad_object(tr!(es: "falta el contenido de {oid} en la subida", en: "the content of {oid} is missing from the upload")))?;
        let had = self.store.blobs().contains(hash);
        let bytes = uploaded(self.store, &self.room, hash)?;
        if object_name("blob", &bytes, oid.len()) != oid {
            return Err(bad_object(
                tr!(es: "lo subido como {oid} no es ese objeto de Git", en: "what was uploaded as {oid} is not that Git object"),
            ));
        }
        let stored = self.store.put_bytes(&bytes)?;
        // Stored here: a file of its own goes at once. What shares the room's one file, a record to
        // be packed among it, goes with it once the history has entered, and so does a file that
        // was packed ahead of the checks: the pack may be written again from it.
        if !had && !staging::of(&self.room).holds(hash) {
            let _ = std::fs::remove_file(self.room.join(hash.to_hex()));
        }
        Ok((stored, bytes.len() as u64))
    }
    // lang:end
}

/// Left in the room while its history is applied, and gone however the apply ends. Found there,
/// the process died applying it: that upload is dropped instead of tried again.
struct Applying(PathBuf);

impl Applying {
    // lang:begin
    fn begin(room: &Path) -> Result<Option<Applying>> {
        if !room.is_dir() {
            return Ok(None);
        }
        let marker = room.join("applying");
        if marker.is_file() {
            // With what counts who waits for each file of the room: left behind, the next upload
            // of the same contents would stay on disk after it is applied.
            drop_room(room, "refused");
            return Err(refused(
                ErrorCode::Conflict,
                "history_apply_crashed",
                tr!(es: "esta subida tumbó el servidor a medio aplicar: no se reintenta y se ha descartado", en: "this upload took the server down halfway through applying: it is not retried and has been discarded"),
            ));
        }
        let file = std::fs::File::create(&marker)?;
        jig_fs::full_fsync(&file)?;
        jig_fs::sync_dir(room)?;
        Ok(Some(Applying(marker)))
    }
    // lang:end
}

impl Drop for Applying {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        // What the apply used up is gone by now: the room goes with the marker, the last of it.
        if let Some(room) = self.0.parent() {
            let writer = crate::uploads::writer_of(room);
            let _one = lock(&writer);
            remove_if_empty(room);
        }
    }
}

/// Removes `room` if nothing is in it. Callers hold its writer lock.
fn remove_if_empty(room: &Path) {
    if std::fs::remove_dir(room).is_ok() {
        lock(&SIZES).remove(room);
    }
}

/// Removes the room on the way out if it was left with nothing: a part that was refused.
struct Tidy<'a>(&'a Path);

impl Drop for Tidy<'_> {
    fn drop(&mut self) {
        remove_if_empty(self.0);
    }
}

/// The newest change of the trunk that came from a Git commit.
fn newest_git(project: &Project) -> Result<Option<(String, TxId)>> {
    for n in (1..=project.store.tip().0).rev() {
        if let Some(git) = project.store.record(TxId(n))?.dossier.git {
            return Ok(Some((git.commit, TxId(n))));
        }
    }
    Ok(None)
}

fn texts(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

// lang:begin
/// The lines of a history file.
fn parse_lines(text: &[u8]) -> Result<Vec<Value>> {
    let lines = text
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(serde_json::from_slice::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            JigError::invalid(
                tr!(es: "archivo de historia ilegible ({e})", en: "unreadable history file ({e})"),
            )
        })?;
    if lines.is_empty() {
        return Err(JigError::invalid(
            tr!(es: "el archivo de historia está vacío", en: "the history file is empty"),
        ));
    }
    Ok(lines)
}

fn hash_of(value: &Value) -> Result<Hash> {
    let text = value
        .as_str()
        .ok_or_else(|| JigError::invalid(tr!(es: "el archivo de historia nombra mal un objeto", en: "the history file names an object wrong")))?;
    Hash::from_hex(text)
}
// lang:end

/// Every content a history names.
fn named_by(lines: &[Value]) -> impl Iterator<Item = Hash> {
    lines.iter().flat_map(|line| {
        let single = [&line["commit"], &line["base"]].into_iter();
        let trees = line["trees"].as_array().into_iter().flatten();
        let blobs = line["blobs"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values());
        single
            .chain(trees)
            .chain(blobs)
            .filter_map(|v| hash_of(v).ok())
    })
}

impl Converted<'_> {
    fn read(&self, value: &Value) -> Result<Vec<u8>> {
        uploaded(self.store, &self.room, &hash_of(value)?)
    }

    /// Takes in the objects of the lines and checks that their commits follow one another, the
    /// first one after `base`.
    fn chain(
        &mut self,
        lines: &[Value],
        commits: &[Commit],
        base: Option<&Commit>,
    ) -> Result<bool> {
        let mut before = base.map(|c| (c.header.sha.clone(), c.tree.clone()));
        for (line, commit) in lines.iter().zip(commits) {
            if commit.parents.first() != before.as_ref().map(|(sha, _)| sha) {
                return Ok(false);
            }
            let length = commit.tree.len();
            for name in line["trees"].as_array().into_iter().flatten() {
                let hash = hash_of(name)?;
                let bytes = uploaded(self.store, &self.room, &hash)?;
                self.trees.insert(object_name("tree", &bytes, length), hash);
            }
            for (oid, name) in line["blobs"].as_object().into_iter().flatten() {
                self.blobs.insert(oid.clone(), hash_of(name)?);
            }
            let old = before.map(|(_, tree)| tree);
            self.steps
                .insert(commit.header.sha.clone(), (old, commit.tree.clone()));
            before = Some((commit.header.sha.clone(), commit.tree.clone()));
        }
        Ok(true)
    }

    /// The `jig.toml` of the tree `root`; `None` when there is one that cannot be read.
    fn config(&mut self, root: &str) -> Result<Option<ProjectConfig>> {
        let Some((mode, oid)) = self.tree(Some(root))?.remove(crate::config::CONFIG_FILE) else {
            return Ok(Some(ProjectConfig::default()));
        };
        if mode == DIR || !self.blobs.contains_key(&oid) {
            return Ok(Some(ProjectConfig::default()));
        }
        let (hash, size) = self.content(&oid)?;
        if size > MAX_CONFIG_BYTES {
            return Ok(None);
        }
        let bytes = self.store.blobs().read_verified(&hash)?;
        Ok(toml::from_str(&String::from_utf8_lossy(&bytes)).ok())
    }
}

impl Server {
    // lang:begin
    /// `history_base(project, commits)`: which of them the trunk can be followed from, and what
    /// entered jig after it. It reads only the records.
    pub(crate) fn history_base(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let asked: HashSet<&str> = texts(&args.0["commits"]).collect();
        if asked.len() > ASKED_MAX {
            return Err(JigError::invalid(
                tr!(es: "'commits' admite {ASKED_MAX} confirmaciones", en: "'commits' takes up to {ASKED_MAX} commits"),
            ));
        }
        let tip = project.store.tip();
        let empty = project.tip_state()?.1.is_empty();
        let origin = newest_git(&project)?;
        let pristine = origin.is_none() && tip.0 == 1 && empty;
        let base = origin.filter(|(commit, _)| asked.contains(commit.as_str()));
        let after = match &base {
            Some((_, tx)) => tx.0,
            None if pristine => tip.0,
            None => 0,
        };
        let mut changes = Vec::new();
        for n in (after + 1..=tip.0).take(ONLY_LISTED) {
            let record = project.store.record(TxId(n))?;
            changes.push(json!({"tx": n, "motive": record.motive}));
        }
        let base = base.map(|(commit, tx)| json!({"commit": commit, "tx": tx.0}));
        Ok(
            json!({"project": project.name, "tx": tip.0, "pristine": pristine, "base": base,
                  "jig_only": {"count": tip.0 - after, "changes": changes}}),
        )
    }
    // lang:end

    /// The project a waiting room is for: it exists, or with `new` it does not.
    fn room_project(&self, args: &Args<'_>) -> Result<Option<Arc<Project>>> {
        let name = args.str("project")?;
        if args.flag("new") {
            self.refuse_existing(name)?;
            return Ok(None);
        }
        Ok(Some(self.project(name)?))
    }

    /// `history_missing(project, hashes, new?)`: which of them a history could not name yet.
    pub(crate) fn history_missing(&self, args: &Args<'_>) -> Result<Value> {
        self.refuse_disk_full()?;
        let project = self.room_project(args)?;
        sweep_rooms(&self.home);
        let room = room_of(&self.home, &uploader(args), args.str("project")?);
        let mut missing = Vec::new();
        in_use(&room, args);
        {
            let writer = crate::uploads::writer_of(&room);
            let _one = lock(&writer);
            for text in texts(&args.0["hashes"]).collect::<HashSet<_>>() {
                let hash = Hash::from_hex(text)?;
                let stored = (project.as_ref()).is_some_and(|p| p.store.blobs().contains(&hash));
                if stored {
                    continue;
                }
                let file = room.join(hash.to_hex());
                if !pack::waits(&room, &hash) {
                    missing.push(text);
                }
                *lock(&WANTED).entry(file).or_default() += 1;
            }
        }
        let mut answer = json!({"missing": missing});
        if let Some(files) = args.0["files"].as_array() {
            let takes = args.flag("takes_secrets");
            let (excluded, kept, refused, looks) =
                self.preview(project.as_deref(), files, takes)?;
            answer["excluded"] = json!(excluded);
            answer["kept_by_filter"] = json!(kept);
            answer["refused"] = json!(refused);
            // Some rule looks inside files: a preview is exact once they are sent whole.
            answer["looks_inside"] = json!(looks);
        }
        Ok(answer)
    }

    // lang:begin
    /// Which of `files` (`{path, size, commit, head, link, deleted}`) an upload would leave out,
    /// and of which jig would keep its version, by the rules `history_apply` goes by.
    fn preview(&self, project: Option<&Project>, files: &[Value], takes: bool) -> Result<Screened> {
        let mut offered = Vec::new();
        for f in files {
            let text = |key: &str| f[key].as_str().unwrap_or("");
            offered.push(Offered {
                path: RelPath::new(text("path"))?,
                size: f["size"].as_u64().unwrap_or(0),
                link: f["link"] == true,
                commit: text("commit").to_string(),
                deleted: f["deleted"] == true,
                head: STANDARD.decode(text("head")).map_err(|_| {
                    JigError::invalid(tr!(es: "'head' no es base64", en: "'head' is not base64"))
                })?,
            });
        }
        // `None`: a `jig.toml` that cannot be read, which keeps every secret out.
        let sent =
            match (offered.iter().rev()).find(|f| f.path.as_str() == crate::config::CONFIG_FILE) {
                Some(f) => toml::from_str::<ProjectConfig>(&String::from_utf8_lossy(&f.head)).ok(),
                None => Some(ProjectConfig::default()),
            };
        let own_rules = match project {
            Some(p) => {
                let file = RelPath::new(crate::config::CONFIG_FILE)?;
                p.tip_state()?.1.get(&file).is_some()
            }
            None => false,
        };
        let arriving = (!own_rules).then(|| arriving_scan(sent.as_ref()));
        let config = match project {
            Some(p) => Some(p.tip_state()?.2),
            None => sent,
        };
        let settings = config.as_ref().map(|c| c.land.clone()).unwrap_or_default();
        let widens = project.map_or_else(|| self.widens_filter(), Project::widens_filter);
        let mut screen = ImportScreen::new(&settings, widens);
        screen.secrets = true;
        screen.arriving = arriving;
        screen.refusing =
            (config.as_ref().filter(|_| own_rules)).map(|c| effective_scan(c.scan.as_ref()));
        let looks = ([&screen.refusing, &screen.arriving].into_iter().flatten())
            .any(|scan| Finder::new(scan).looks());
        screen.scan = (config.filter(|_| takes)).map(|c| effective_scan(c.scan.as_ref()));
        screen.listed = usize::MAX;
        screen.versioned = match project {
            Some(p) => {
                let (tip, manifest, _) = p.tip_state()?;
                tip.0 == 1 && manifest.is_empty()
            }
            None => true,
        };
        let has = match project {
            Some(p) => p.tip_state()?.1,
            None => Default::default(),
        };
        screen.preview(&offered, &has)?;
        Ok((screen.report().1, screen.kept(), screen.refused(), looks))
    }
    // lang:end

    /// `history_put(project, hash, offset, data, last, new?)`: one part of one content of a
    /// history. With `new` the project does not exist yet.
    pub(crate) fn history_put(&self, args: &Args<'_>) -> Result<Value> {
        let outcome = self.put_one(args);
        if outcome.is_ok() {
            self.note_upload(args, "history_put");
        }
        self.drop_if_over_quota(args, &outcome);
        outcome
    }

    /// Says in the diary that the history upload of this request is under way.
    fn note_upload(&self, args: &Args<'_>, op: &'static str) {
        let Ok(name) = args.str("project") else {
            return;
        };
        if args.flag("new") {
            return;
        }
        let Ok(project) = self.project(name) else {
            return;
        };
        let room = room_of(&self.home, &uploader(args), name);
        if !room.is_dir() {
            return;
        }
        let bytes = size_of(&room).0;
        if bytes > 0 {
            crate::upload_events::holds(&room, &project, op, args, bytes);
        }
    }

    /// An upload refused for its size or for a quota leaves no room. Call it with no lock of the
    /// room held.
    fn drop_if_over_quota(&self, args: &Args<'_>, outcome: &Result<Value>) {
        if let Err(e) = outcome
            && e.code == ErrorCode::QuotaExceeded
            && let Ok(name) = args.str("project")
            && jig_store::validate_name(name).is_ok()
        {
            drop_room(&room_of(&self.home, &uploader(args), name), "rejected");
        }
    }

    // lang:begin
    fn put_one(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.room_project(args)?;
        let name = args.str("project")?;
        jig_store::validate_name(name)?;
        let part = Part::of(args)?;
        let owner = uploader(args);
        let room = room_of(&self.home, &owner, name);
        if let Some(p) = &project {
            p.ensure_open()?;
            if p.store.blobs().contains(&part.hash) {
                return Ok(json!({"stored": true}));
            }
        }
        let (each, total) = self.room_caps(args, project.as_deref());
        part.check_max(each)?;
        sweep_rooms(&self.home);
        let writer = crate::uploads::writer_of(&room);
        let _one = lock(&writer);
        if project.is_none() {
            self.refuse_more_pending(&owner, &room)?;
        }
        std::fs::create_dir_all(&room)?;
        // Dropped before the writer lock is.
        let _tidy = Tidy(&room);
        in_use(&room, args);
        let (bytes, files) = size_of(&room);
        let file = part.hash.to_hex();
        let staged = staging::of(&room);
        if staged.holds(&part.hash) {
            return Ok(json!({"stored": true}));
        }
        let most = self.intake.history_objects_max;
        if files as u64 >= most && !room.join(format!("{file}.part")).exists() {
            return Err(JigError::invalid(tr!(es: "una subida de historia no pasa de {most} objetos ([intake] history_objects_max de jigd.toml)", en: "a history upload holds at most {most} objects ([intake] history_objects_max in jigd.toml)"))
            .with_details(json!({"reason": "too_large", "max_files": most})));
        }
        let admit = |more: u64| {
            if bytes.saturating_add(more) > total {
                return Err(JigError::new(
                    ErrorCode::QuotaExceeded,
                    tr!(es: "la subida pasa de {total} bytes", en: "the upload is over {total} bytes"),
                )
                .with_details(json!({"reason": "upload_too_large", "max": total})));
            }
            self.refuse_disk_full()?;
            self.check_pending_uploads(args, more)?;
            project.as_ref().map_or(Ok(()), |p| {
                p.check_staging_quota(more, self.intake.staging_slack())
            })
        };
        // A content that comes whole, as almost all do, needs no file of its own.
        if let Some(data) = part.whole()
            && !room.join(format!("{file}.part")).exists()
            && !room.join(&file).is_file()
        {
            admit(data.len() as u64)?;
            let mut batch = staging::Batch::default();
            batch.add(part.hash, false, data);
            staged.append(batch)?;
            lock(&SIZES).insert(room.clone(), (bytes + data.len() as u64, files + 1));
            return Ok(json!({"stored": true}));
        }
        let before = std::fs::metadata(room.join(format!("{file}.part"))).map(|m| m.len());
        let answer = part.store_in(&room, &file, &admit);
        // Counted from the files, whatever happened.
        let after = std::fs::metadata(room.join(&file))
            .or_else(|_| std::fs::metadata(room.join(format!("{file}.part"))))
            .map_or(0, |m| m.len());
        let was = *before.as_ref().unwrap_or(&0);
        let new_file = before.is_err() && after > 0 || before.is_err() && room.join(&file).exists();
        lock(&SIZES).insert(
            room.clone(),
            (
                (bytes + after).saturating_sub(was),
                files + usize::from(new_file),
            ),
        );
        answer
    }
    // lang:end

    /// The most one content of an upload may weigh, and the most its room may hold.
    fn room_caps(&self, args: &Args<'_>, project: Option<&Project>) -> (u64, u64) {
        let max = self.intake.import_max();
        match project {
            Some(p) => (p.land_max.load(Ordering::Relaxed), max),
            None => {
                let asked = args.0["quota_bytes"].as_u64().filter(|n| *n > 0);
                let quota = asked.or_else(|| self.default_quota(args));
                (self.intake.land_max(), quota.map_or(max, |q| q.min(max)))
            }
        }
    }

    // lang:begin
    /// A few projects that do not exist per identity; one already under way is never refused.
    /// Call it with the writer lock of `room` held.
    fn refuse_more_pending(&self, owner: &str, room: &Path) -> Result<()> {
        if room.exists() {
            return Ok(());
        }
        let prefix = format!("{owner}.");
        let others: Vec<String> = std::fs::read_dir(rooms(&self.home))
            .into_iter()
            .flatten()
            .flatten()
            // A room with nothing in it is no upload.
            .filter(|e| std::fs::read_dir(e.path()).is_ok_and(|mut d| d.next().is_some()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter_map(|f| f.strip_prefix(&prefix).map(str::to_string))
            .filter(|other| self.project(other).is_err())
            .collect();
        if others.len() >= crate::gitupload::NEW_PENDING_MAX {
            return Err(crate::gitupload::too_many_pending(
                &others,
                &tr!(es: "24 h sin uso", en: "24 h without use"),
            ));
        }
        Ok(())
    }
    // lang:end

    /// `history_apply(project, hash, new?, allow_mass_delete?)`: the commits of the history file
    /// `hash`. On a project that exists, one `land` each, all of them checked before the first one
    /// enters; with `new`, the project is made with `@1..@N`.
    pub(crate) fn history_apply(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        self.apply_upload(request_id, args, false)
    }

    /// `push_apply`: as `history_apply`, with a file of fichas in place of the history.
    pub(crate) fn push_apply(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        self.apply_upload(request_id, args, true)
    }

    fn apply_upload(&self, request_id: &str, args: &Args<'_>, push: bool) -> Result<Value> {
        let name = args.str("project")?;
        let hash = Hash::from_hex(args.str("hash")?)?;
        let new = args.flag("new");
        let mut asked = json!({"project": name, "hash": hash.to_hex()});
        if push {
            asked["linked_origin"] = json!(args.opt_str("linked_origin")?);
            asked["expected"] = json!(args.opt_u64("expect_pushed_up_to")?);
        }
        if !new
            && !request_id.is_empty()
            && let Some(entry) = ledger::lookup(&self.home, request_id)?
            && entry.check.as_ref() == Some(&asked)
        {
            return Ok(entry.response);
        }
        if new
            && !request_id.is_empty()
            && let Some(replayed) = self.replay_import(request_id, name)?
        {
            return Ok(replayed);
        }
        let _slot = self.applies.enter(&uploader(args), &self.intake)?;
        let _running = crate::writer::Writer::current().running().enter();
        let room = room_of(&self.home, &uploader(args), name);
        // One apply of a room at a time, also where several applies run at once.
        let own = crate::uploads::writer_of(&room.join("applying-turn"));
        let _own = match own.try_lock() {
            Ok(turn) => turn,
            Err(TryLockError::Poisoned(turn)) => turn.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(crate::gitcaps::apply_busy()),
        };
        let mut named = vec![hash];
        let _cache = staging::rebuilding(&room);
        // A request asked again after the first one finished finds its history used up: it is told
        // what that one did. The same identity, project and history only.
        let done = format!(
            "history_applied\0{push}\0{}\0{name}\0{}",
            uploader(args),
            hash.to_hex()
        );
        if !pack::waits(&room, &hash)
            && let Some(response) = self.applied_before(&done, name, &asked)?
        {
            return Ok(response);
        }
        #[cfg(feature = "test-rig")]
        let held = crate::rig::stall(&self.home);
        let outcome = self.apply_from_room(request_id, args, &room, &hash, &mut named, push);
        // Refused or failed: nothing of it stays. It stays to be sent again only when the server was
        // busy, or something of it is missing.
        // A token that ran out takes nothing away: a new one goes on.
        if let Err(e) = &outcome
            && e.code != ErrorCode::Busy
            && e.details["reason"] != "unknown_blob"
            && e.details["reason"] != "token_expired"
        {
            let why = match e.details["reason"].as_str() {
                Some("token_revoked") => "revoked",
                Some("frozen") => "frozen",
                _ => "refused",
            };
            discard(&room, &named, why);
        }
        let response = outcome?;
        // Said here: until the apply's marker is gone the room is still there.
        if !room.exists() {
            crate::upload_events::ended(&room, "applied", 0);
        }
        if let Some(check) = self.applied_check(name, &response, &asked) {
            let entry = LedgerEntry {
                op: "history_applied".into(),
                response: response.clone(),
                check: Some(check),
            };
            ledger::store(&self.home, &done, &entry, true)?;
        }
        if !new && !request_id.is_empty() {
            let entry = LedgerEntry {
                op: "history_apply".into(),
                response: response.clone(),
                check: Some(asked),
            };
            ledger::store(&self.home, request_id, &entry, true)?;
        }
        #[cfg(feature = "test-rig")]
        {
            drop(_slot);
            std::thread::sleep(held);
        }
        Ok(response)
    }

    /// What an apply that answered `response` asked for, with the manifest it left the trunk at.
    fn applied_check(&self, name: &str, response: &Value, asked: &Value) -> Option<Value> {
        let project = self.project(name).ok()?;
        let record = project.store.record(TxId(response["tx"].as_u64()?)).ok()?;
        let mut check = asked.clone();
        check["manifest"] = json!(record.manifest.to_hex());
        Some(check)
    }

    /// The answer of an earlier apply noted as `done`, while what it entered is still there: a project
    /// deleted and made again under its name is another.
    fn applied_before(&self, done: &str, name: &str, asked: &Value) -> Result<Option<Value>> {
        let Some(entry) = ledger::lookup(&self.home, done)? else {
            return Ok(None);
        };
        let still = self.applied_check(name, &entry.response, asked);
        Ok((still.is_some() && still == entry.check).then_some(entry.response))
    }

    fn apply_from_room(
        &self,
        request_id: &str,
        args: &Args<'_>,
        room: &Path,
        hash: &Hash,
        named: &mut Vec<Hash>,
        push: bool,
    ) -> Result<Value> {
        let project = self.room_project(args)?;
        let hash = *hash;
        // One history at a time on a project: the second one sees what the first one entered.
        let turn = (project.as_ref()).map(|p| crate::uploads::writer_of(&p.home.join(ROOMS)));
        let _turn = turn.as_deref().map(lock);
        let _marker = Applying::begin(room)?;
        if push {
            let project = project.as_deref();
            let outcome = self.apply_push(request_id, args, project, room, &hash, named);
            if outcome.is_ok() {
                clear(room, named);
            }
            return outcome;
        }
        let lines = match &project {
            Some(p) => parse_lines(&uploaded(&p.store, room, &hash)?)?,
            None => {
                let text = pack::whole(room, &hash).filter(|b| Hash::of(b) == hash);
                parse_lines(&text.ok_or_else(|| {
                    refused(ErrorCode::NotFound, "unknown_blob", missing_because(room))
                })?)?
            }
        };
        named.extend(named_by(&lines));
        let outcome = match &project {
            Some(p) => self.apply_history(args, p, room, &lines),
            None => self.create_from_history(request_id, args, room, lines),
        };
        // What the history named has been used.
        if outcome.is_ok() {
            clear(room, named);
        }
        outcome
    }

    fn create_from_history(
        &self,
        request_id: &str,
        args: &Args<'_>,
        room: &Path,
        lines: Vec<Value>,
    ) -> Result<Value> {
        let name = args.str("project")?;
        self.imports.begin(name)?;
        let outcome = self.build_from_history(request_id, args, room, lines);
        self.imports.finish(name, &outcome);
        outcome
    }

    // lang:begin
    fn build_from_history(
        &self,
        request_id: &str,
        args: &Args<'_>,
        room: &Path,
        lines: Vec<Value>,
    ) -> Result<Value> {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(self.intake.import_timeout_s);
        let name = args.str("project")?;
        let staged = Store::stage(&self.home, name)?;
        let staging = staged.dir().to_path_buf();
        let built = self.prepare_new(&staged, args).and_then(|slot| {
            let mut source = Converted {
                store: &staged,
                room: room.to_path_buf(),
                trees: HashMap::new(),
                blobs: HashMap::new(),
                steps: HashMap::new(),
            };
            let mut commits = lines
                .iter()
                .map(|line| parse_commit(&source.read(&line["commit"])?))
                .collect::<Result<Vec<_>>>()?;
            // `git import` without history: one commit's tree, whatever it follows.
            let alone = args.flag("alone");
            if alone {
                if commits.len() != 1 {
                    return Err(JigError::invalid(
                        tr!(es: "sin historia se sube una sola confirmación", en: "without history a single commit is uploaded"),
                    ));
                }
                commits[0].parents.clear();
            }
            let branch = declared(args, "branch")?.unwrap_or_else(|| "main".into());
            if !source.chain(&lines, &commits, None)? {
                return Err(refused(
                    ErrorCode::Conflict,
                    "non_fast_forward",
                    tr!(es: "lo subido no es una historia de primer padre desde su principio", en: "what you uploaded is not a first-parent history from its start"),
                ));
            }
            // The lists of the file are in `source` now: they are freed before the contents go in.
            let merged: Vec<Vec<String>> = (lines.into_iter())
                .map(|line| texts(&line["merged"]).map(str::to_string).collect())
                .collect();
            let head_tree = commits.last().map(|c| c.tree.clone());
            let headers: Vec<Header> = commits.into_iter().map(|c| c.header).collect();
            let config = match head_tree {
                Some(tree) => source.config(&tree)?,
                None => Some(ProjectConfig::default()),
            };
            let settings = config.as_ref().map(|c| c.land.clone()).unwrap_or_default();
            let mut screen = ImportScreen::new(&settings, self.widens_filter());
            screen.deadline = Some(deadline);
            screen.secrets = true;
            screen.arriving = Some(arriving_scan(config.as_ref()));
            screen.scan = (config.filter(|_| args.flag("takes_secrets")))
                .map(|c| effective_scan(c.scan.as_ref()));
            screen.listed = usize::MAX;
            screen.versioned = true;
            // With history, what it adds goes into a pack before anything reads it: it is never a
            // loose file. What the filter is bound to leave out stays out of the pack.
            let ahead = match alone {
                true => None,
                false => {
                    let max = self.intake.tree_caps().max_changes();
                    let never = crate::landfilter::never_lands;
                    let wanted = added_by(max, &mut source, &headers, never, deadline)?;
                    let out = |content: &[u8]| screen.leaves_out(content);
                    Some(Ahead::pack(&staged, room, wanted, &out, deadline)?)
                }
            };
            let author = Author {
                agent: declared(args, "agent")?.unwrap_or_else(|| "agent".into()),
                model: declared(args, "model")?,
                human: declared(args, "human")?,
                responsible: crate::caller::responsible_of(args)?,
            };
            let mut build = Build::new(&staged, screen, self.intake.tree_caps());
            let total = headers.len() as u64;
            for (header, merged) in headers.into_iter().zip(merged) {
                check_deadline(Some(deadline))?;
                let raws = source.changes(&header, self.intake.tree_caps().max_changes())?;
                let how = How {
                    branch: alone.then_some(branch.as_str()),
                    uploader: Some(&author),
                    merged,
                };
                build.commit(header, raws, how, &mut |oid| source.content(oid))?;
                self.imports.step(name, build.commits(), total);
            }
            let mut response = build.finish(&branch, !alone, started)?;
            if let Some(ahead) = ahead {
                ahead.settle(&staged, room, deadline)?;
                response["ms"] = json!(started.elapsed().as_millis() as u64);
            }
            response["project"] = json!(name);
            Ok((response, slot))
        });
        let (response, _slot) = match built {
            Ok(done) => done,
            Err(e) => {
                drop(staged);
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        self.publish_import(request_id, name, staged, response)
    }

    fn apply_history(
        &self,
        args: &Args<'_>,
        project: &Project,
        room: &Path,
        lines: &[Value],
    ) -> Result<Value> {
        project.ensure_open()?;
        let deadline = Instant::now() + Duration::from_secs(self.intake.import_timeout_s);
        let tip = project.store.tip();
        let manifest = project.tip_state()?.1;
        let newest = newest_git(project)?;
        let pristine = newest.is_none() && tip.0 == 1 && manifest.is_empty();
        let last = newest.as_ref().map(|(commit, _)| commit.clone());
        // Only the tip is followed: a commit's files would write over what jig has on top of it.
        let origin = newest
            .filter(|(_, tx)| *tx == tip)
            .map(|(commit, _)| commit);
        let max = project.tree_caps.push_commits;
        if lines.len() as u64 > max && !pristine {
            return Err(JigError::invalid(tr!(es: "se suben {} confirmaciones y a un proyecto que ya existe entran como mucho {max} por vez ([intake] push_commits de jigd.toml): sube por partes", en: "{} commits are uploaded and a project that already exists takes at most {max} at a time ([intake] push_commits in jigd.toml): upload in parts", lines.len()))
            .with_details(json!({"reason": "too_many_commits", "max": max, "count": lines.len()})));
        }
        let mut source = Converted {
            store: &project.store,
            room: room.to_path_buf(),
            trees: HashMap::new(),
            blobs: HashMap::new(),
            steps: HashMap::new(),
        };
        let commits = lines
            .iter()
            .map(|line| parse_commit(&source.read(&line["commit"])?))
            .collect::<Result<Vec<_>>>()?;
        let Some(head) = commits.last().map(|c| c.header.sha.clone()) else {
            return Err(JigError::invalid(
                tr!(es: "el archivo de historia está vacío", en: "the history file is empty"),
            ));
        };
        if last.as_deref() == Some(head.as_str()) {
            return Ok(json!({"project": project.name, "tx": tip.0, "commits": 0,
                             "head": head, "up_to_date": true, "entered": []}));
        }
        // What the first commit says it follows is compared before anything else is read: whoever
        // lost a race learns that, not that something is missing.
        let follows = commits.first().and_then(|c| c.parents.first());
        if follows != origin.as_ref() || (origin.is_none() && !pristine) {
            return Err(non_fast_forward(tip));
        }
        let base = match &origin {
            None => None,
            Some(origin) => {
                let commit = parse_commit(&source.read(&lines[0]["base"])?)?;
                if commit.header.sha != *origin {
                    return Err(non_fast_forward(tip));
                }
                Some(commit)
            }
        };
        if !source.chain(lines, &commits, base.as_ref())? {
            return Err(non_fast_forward(tip));
        }
        // A project created empty takes a whole history, as an import does.
        let mut given = args.0.clone();
        if pristine {
            given["allow_mass_delete"] = json!(true);
        }
        let args = &Args(&given);
        let mut names = Spellings::default();
        for (path, entry) in &manifest.entries {
            if entry.kind != jig_types::EntryKind::Dir {
                names.add(path.as_str())?;
            }
        }
        let headers: Vec<Header> = commits.into_iter().map(|c| c.header).collect();
        // Before the checks read them: `content` then finds each one stored and writes nothing.
        let max = project.tree_caps.max_changes();
        let wanted = added_by(max, &mut source, &headers, |_| false, deadline)?;
        let mut packed = pack_contents(project, room, &wanted, deadline)?;
        let mut tracked = Tracked::new(&mut source);
        let mut used = HashSet::new();
        let outcome = (|| -> Result<Value> {
            // `_pinned` keeps `gc` off the contents until the lands name them.
            let (mut steps, mut pinned, excluded, warned) =
                self.check_steps(args, project, names, headers, true, deadline, &mut tracked)?;
            used.extend(hashes_of(&steps));
            // What a filter left out is not kept. A pack cannot lose one content: it is taken
            // back and written again with what enters.
            if !packed.written.is_subset(&used) {
                pinned.clear();
                packed.undo()?;
                pinned.push(project.pin(used.iter().copied()));
                let kept: Vec<Hash> = (wanted.iter().copied())
                    .filter(|hash| used.contains(hash))
                    .collect();
                packed = pack_contents(project, room, &kept, deadline)?;
            }
            for (step, line) in steps.iter_mut().zip(lines) {
                step.merged = texts(&line["merged"]).map(str::to_string).collect();
            }
            let changes: Vec<usize> = (steps.iter())
                .filter(|s| !s.files.is_empty())
                .map(|s| s.files.len())
                .collect();
            crate::identity_caps::check(project.base_name(), &changes)?;
            crate::writer::Writer::current()
                .admit_paths(steps.iter().flat_map(|s| s.files.iter().map(|f| &f.path)))?;
            let mut response =
                self.land_bundle(args, project, tip, &head, steps, deadline, true)?;
            warned.tell(&mut response);
            let (kept, excluded): (Vec<Value>, Vec<Value>) =
                (excluded.into_iter()).partition(|f| f["kept_by_filter"] == true);
            if !excluded.is_empty() {
                response["excluded_count"] = json!(excluded.len());
                response["excluded"] = json!(excluded);
            }
            if !kept.is_empty() {
                response["kept_by_filter"] = json!(kept);
            }
            Ok(response)
        })();
        tracked.forget(project, outcome.is_ok().then_some(&used));
        if outcome.is_ok() {
            packed.entered();
        }
        outcome
    }
    // lang:end
}

/// The contents the commits of a history add, in history order. Blocked paths are left out: they
/// are never stored. What is wrong with a commit is left for the checks to report.
fn added_by(
    max: usize,
    source: &mut Converted<'_>,
    commits: &[Header],
    never: fn(&RelPath) -> bool,
    deadline: Instant,
) -> Result<Vec<Hash>> {
    let mut seen = HashSet::new();
    let mut added = Vec::new();
    for commit in commits {
        check_deadline(Some(deadline))?;
        let Ok(raws) = source.changes(commit, max) else {
            break;
        };
        for raw in raws {
            if raw.status == b'D'
                || !matches!(raw.new_mode.as_str(), "100644" | "100755" | "120000")
                || safe_path(&raw.path).map_or(true, |path| {
                    jig_scan::is_blocked_path(&path) || never(&path)
                })
            {
                continue;
            }
            if let Some(hash) = source.blobs.get(&raw.new_sha)
                && seen.insert(*hash)
            {
                added.push(*hash);
            }
        }
    }
    Ok(added)
}

/// What [`pack_contents`] wrote, kept from `gc`. Dropped without [`Packed::entered`], what nothing
/// refers to is removed again: a refused upload leaves none of its contents. Drop it outside the
/// project's gate.
pub(crate) struct Packed<'a> {
    project: &'a Project,
    pins: Option<Pinned>,
    written: HashSet<Hash>,
    pack: Option<String>,
}

impl Packed<'_> {
    pub(crate) fn entered(mut self) {
        self.written.clear();
    }

    /// Removes what was written and nothing refers to. Call it with no other pin on it.
    fn undo(&mut self) -> Result<()> {
        self.pins = None;
        self.project
            .sweep_with(&self.written, self.pack.as_deref())?;
        self.written.clear();
        self.pack = None;
        Ok(())
    }
}

impl Drop for Packed<'_> {
    fn drop(&mut self) {
        self.pins = None;
        if let Err(e) = self.project.sweep_with(&self.written, self.pack.as_deref()) {
            eprintln!(
                "jigd: {}: lo de una subida rechazada queda hasta gc ({})",
                self.project.name, e.message
            );
        }
    }
}

/// Writes straight into one pack the contents `hashes` wait with in `room`, as the records the
/// client built, so that applying them leaves no loose blob behind and the quota is charged what
/// they take packed. `hashes` is in history order, so a delta finds its base already written. Each
/// content is checked against its hash; a missing one is left for the checks to report. What the
/// filters leave out of a history that enters is the caller's to take back. Call it before the
/// checks, and [`Packed::entered`] once the history is in.
pub(crate) fn pack_contents<'a>(
    project: &'a Project,
    room: &Path,
    hashes: &[Hash],
    deadline: Instant,
) -> Result<Packed<'a>> {
    let mut packed = Packed {
        project,
        pins: Some(project.pin(hashes.iter().copied())),
        written: HashSet::new(),
        pack: None,
    };
    let _gate = project.ext.gate.enter();
    let all = |_: &[u8]| false;
    packed.pack = write_pack(
        &project.store,
        room,
        hashes,
        &all,
        deadline,
        &mut packed.written,
    )?;
    Ok(packed)
}

/// Writes into one new pack of `store` the contents `hashes` wait with in `room` and the store does
/// not have, except those `skip` answers for, each one added to `written` before it goes in. Answers
/// the name of the pack; `None` when there was nothing or so little that it was left loose.
fn write_pack(
    store: &Store,
    room: &Path,
    hashes: &[Hash],
    skip: &dyn Fn(&[u8]) -> bool,
    deadline: Instant,
    written: &mut HashSet<Hash>,
) -> Result<Option<String>> {
    store.mark_packs_allowed()?;
    let blobs = store.blobs();
    let mut series = blobs.series()?;
    for hash in hashes {
        check_deadline(Some(deadline))?;
        if blobs.contains(hash) {
            continue;
        }
        let Some((content, _)) = pack::waiting_content(Some(store), room, hash, u8::MAX)? else {
            continue;
        };
        if skip(&content) {
            continue;
        }
        written.insert(*hash);
        match pack::record_of(room, hash) {
            Some(record) => series.add_record(*hash, record, content)?,
            None => {
                series.add(content)?;
            }
        }
    }
    series.publish_named()
}

/// What an import with history wrote into a pack of its staged project ahead of the checks. All of
/// it is in the staging folder, which goes whole if the import does not finish.
struct Ahead {
    wanted: Vec<Hash>,
    written: HashSet<Hash>,
    pack: Option<String>,
}

impl Ahead {
    fn pack(
        store: &Store,
        room: &Path,
        wanted: Vec<Hash>,
        skip: &dyn Fn(&[u8]) -> bool,
        deadline: Instant,
    ) -> Result<Ahead> {
        let mut written = HashSet::new();
        let pack = write_pack(store, room, &wanted, skip, deadline, &mut written)?;
        Ok(Ahead {
            wanted,
            written,
            pack,
        })
    }

    /// Call it once the commits are in, before the project is published. What the filters left out
    /// is taken out: a pack cannot lose one content, so it is removed and written again with what
    /// the changes name. Then the loose manifest records are packed.
    fn settle(self, store: &Store, room: &Path, deadline: Instant) -> Result<()> {
        let mut used = HashSet::new();
        for n in 1..=store.tip().0 {
            check_deadline(Some(deadline))?;
            for change in &store.record(TxId(n))?.changes {
                if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &change.op {
                    used.insert(e.hash);
                }
            }
        }
        let blobs = store.blobs();
        if !self.written.is_subset(&used) {
            #[cfg(test)]
            REWRITTEN.set(REWRITTEN.get() + 1);
            if let Some(name) = &self.pack {
                blobs.drop_pack(name)?;
            }
            for hash in self.written.difference(&used) {
                blobs.remove_loose(hash)?;
            }
            let kept: Vec<Hash> = (self.wanted.into_iter())
                .filter(|hash| used.contains(hash))
                .collect();
            let all = |_: &[u8]| false;
            write_pack(store, room, &kept, &all, deadline, &mut HashSet::new())?;
            if let Some(lost) = kept.iter().find(|hash| !blobs.contains(hash)) {
                return Err(JigError::corrupt(format!("blob {lost} was not stored")));
            }
        }
        let records: HashSet<Hash> = (blobs.list_records(Duration::ZERO).into_iter())
            .map(|record| record.0)
            .collect();
        if records.len() >= PACK_RECORDS {
            check_deadline(Some(deadline))?;
            blobs.repack(&jig_store::RepackOptions {
                grace: Duration::ZERO,
                max_depth: jig_store::DEFAULT_MAX_DEPTH,
                is_live: &|hash| records.contains(hash) || used.contains(hash),
                keep_loose: &|_| false,
                hints: &HashMap::new(),
                dry_run: false,
                max_loose_bytes: None,
                keep_old_packs: true,
                cache_bytes: 16 << 20,
                pause: &|| {},
            })?;
        }
        Ok(())
    }
}

/// A text the request declares, without its spaces.
fn declared(args: &Args<'_>, key: &str) -> Result<Option<String>> {
    Ok(args
        .opt_str(key)?
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string))
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use jig_types::{Hash, TxId};
    use serde_json::{Value, json};

    use crate::gitupload::{Fixture, fixture};

    /// The bytes of a Git object, as they are.
    fn object(fx: &Fixture, kind: &str, oid: &str) -> Vec<u8> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(fx.repo.path())
            .args(["cat-file", kind, oid])
            .output()
            .unwrap();
        assert!(out.status.success(), "cat-file {kind} {oid}");
        out.stdout
    }

    /// Uploads `bytes` as a content of the project `p` and answers its hash.
    fn put(fx: &Fixture, bytes: &[u8]) -> String {
        put_in(fx, "p", bytes)
    }

    fn put_in(fx: &Fixture, project: &str, bytes: &[u8]) -> String {
        let hash = Hash::of(bytes).to_hex();
        let new = fx.server.project(project).is_err();
        let parts = bytes.len().div_ceil(1 << 20).max(1);
        for (at, part) in (0..parts).map(|n| (n << 20, n + 1 == parts)) {
            let data = STANDARD.encode(&bytes[at..bytes.len().min(at + (1 << 20))]);
            fx.ok(
                "history_put",
                json!({"project": project, "new": new, "hash": hash, "offset": at, "last": part,
                       "data": data}),
            );
        }
        hash
    }

    /// One line of the history file for `oid`: the commit, every tree of it and of its parent, and
    /// every file it has.
    fn line(fx: &Fixture, oid: &str) -> Value {
        line_in(fx, "p", oid)
    }

    fn line_in(fx: &Fixture, project: &str, oid: &str) -> Value {
        let mut trees = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        let parents = fx.git(&["rev-list", "--parents", "-n", "1", oid]);
        for commit in parents.split(' ') {
            let root = fx.git(&["rev-parse", &format!("{commit}^{{tree}}")]);
            trees.insert(put_in(fx, project, &object(fx, "tree", &root)));
            for entry in fx.git(&["ls-tree", "-r", "-t", commit]).lines() {
                let (head, _) = entry.split_once('\t').unwrap();
                let mut part = head.split(' ').skip(1);
                let (kind, id) = (part.next().unwrap(), part.next().unwrap());
                if kind == "tree" {
                    trees.insert(put_in(fx, project, &object(fx, "tree", id)));
                } else {
                    blobs.insert(id.to_string(), put_in(fx, project, &object(fx, "blob", id)));
                }
            }
        }
        json!({"commit": put_in(fx, project, &object(fx, "commit", oid)), "trees": trees, "blobs": blobs})
    }

    /// Uploads the history of `oids`, oldest first, on `base`, and applies it.
    fn apply_lines(fx: &Fixture, base: Option<&str>, mut lines: Vec<Value>) -> Value {
        if let Some(base) = base {
            lines[0]["base"] = json!(put(fx, &object(fx, "commit", base)));
        }
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let hash = put(fx, text.as_bytes());
        fx.server
            .handle_value(json!({"id": "", "op": "history_apply",
            "args": {"project": "p", "hash": hash, "agent": "subidor"}}))
    }

    fn apply(fx: &Fixture, base: Option<&str>, oids: &[&str]) -> Value {
        let lines = oids.iter().map(|oid| line(fx, oid)).collect();
        apply_lines(fx, base, lines)
    }

    fn commit(fx: &Fixture, path: &str, text: &str, message: &str) -> String {
        let file = fx.repo.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
        fx.git(&["add", "-A"]);
        fx.git(&["commit", "-q", "-m", message]);
        fx.git(&["rev-parse", "HEAD"])
    }

    #[test]
    fn a_history_of_several_commits_meets_the_scan_of_the_target() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "jig.toml", "[scan]\nkeys = \"block\"\n", "reglas");
        let entered = apply(&fx, None, &[&one]);
        assert_eq!(entered["ok"], true, "{entered}");
        let two = commit(&fx, "a.txt", "uno\n", "limpio");
        let marker = "-----BEGIN ".to_string() + "PRIVATE KEY-----\nAAAAprueba\n";
        let three = commit(&fx, "notas.txt", &marker, "con clave");
        let refused = apply(&fx, Some(&one), &[&two, &three]);
        assert_eq!(refused["error"]["code"], "BlockedPath", "{refused}");
        assert!(!refused.to_string().contains("AAAAprueba"), "{refused}");
        let project = fx.server.project("p").unwrap();
        assert_eq!(project.store.tip().0, 2, "nothing of it entered");
        let hash = Hash::of(marker.as_bytes());
        assert!(!project.store.blobs().contains(&hash), "it was not kept");
    }

    #[test]
    fn an_upload_that_was_being_applied_when_the_process_died_is_not_tried_again() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let line = line(&fx, &one);
        let rooms = fx.server.home.join("uploads").join(super::ROOMS);
        let room = std::fs::read_dir(&rooms).unwrap().next().unwrap().unwrap();
        std::fs::write(room.path().join("applying"), b"").unwrap();
        let refused = apply_lines(&fx, None, vec![line]);
        assert_eq!(
            refused["error"]["details"]["reason"], "history_apply_crashed",
            "{refused}"
        );
        assert!(!room.path().exists(), "what was staged is dropped");
        let again = apply(&fx, None, &[&one]);
        assert_eq!(again["ok"], true, "{again}");
        assert!(!room.path().join("applying").exists());
    }

    /// Every file under `dir`.
    fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match entry.path() {
                path if path.is_dir() => found.extend(files_under(&path)),
                path => found.push(path),
            }
        }
        found
    }

    #[test]
    fn a_discarded_upload_does_not_keep_the_next_one_on_disk() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let rooms = fx.server.home.join("uploads").join(super::ROOMS);
        // As a client does: it says what it has to send, sends it and applies.
        let sent = || {
            let line = line(&fx, &one);
            let mut hashes = vec![line["commit"].clone()];
            hashes.extend(line["trees"].as_array().unwrap().clone());
            hashes.extend(line["blobs"].as_object().unwrap().values().cloned());
            fx.ok("history_missing", json!({"project": "p", "hashes": hashes}));
            line
        };
        let first = sent();
        let room = std::fs::read_dir(&rooms).unwrap().next().unwrap().unwrap();
        std::fs::write(room.path().join("applying"), b"").unwrap();
        let refused = apply_lines(&fx, None, vec![first]);
        assert_eq!(
            refused["error"]["details"]["reason"], "history_apply_crashed",
            "{refused}"
        );
        let again = apply_lines(&fx, None, vec![sent()]);
        assert_eq!(again["ok"], true, "{again}");
        assert_eq!(files_under(&rooms), Vec::<std::path::PathBuf>::new());
    }

    #[test]
    fn imports_leave_no_room_behind_and_an_empty_one_is_not_pending() {
        let fx = fixture();
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let rooms = fx.server.home.join("uploads").join(super::ROOMS);
        let left = || std::fs::read_dir(&rooms).map_or(0, |d| d.count());
        for n in 1..=6 {
            let name = format!("p{n}");
            let text = format!("{}\n", line_in(&fx, &name, &one));
            let hash = put_in(&fx, &name, text.as_bytes());
            let made = fx.ok(
                "history_apply",
                json!({"project": name, "hash": hash, "new": true}),
            );
            assert_eq!(made["tx"], 1, "{made}");
            assert_eq!(left(), 0, "import {n} left its room");
        }
        // One refused at its first part, and one refused when applied.
        let refused = fx.call(
            "history_put",
            json!({"project": "q", "new": true, "hash": Hash::of(b"xx").to_hex(), "offset": 0,
                   "last": true, "quota_bytes": 1, "data": STANDARD.encode(b"xx")}),
        );
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(left(), 0, "a refused part left its room");
        // Over the quota with something already waiting: that goes too.
        put_in(&fx, "n", b"waits\n");
        let refused = fx.call(
            "history_put",
            json!({"project": "n", "new": true, "hash": Hash::of(b"0123456789").to_hex(),
                   "offset": 0, "last": true, "quota_bytes": 8,
                   "data": STANDARD.encode(b"0123456789")}),
        );
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert_eq!(left(), 0, "a part over the quota left its room");
        // And an apply refused by the quota.
        fx.ok("project_create", json!({"project": "full"}));
        let text = format!("{}\n", line_in(&fx, "full", &one));
        let hash = put_in(&fx, "full", text.as_bytes());
        let project = fx.server.project("full").unwrap();
        project.set_quota(Some(1)).unwrap();
        let refused = fx.call("history_apply", json!({"project": "full", "hash": hash}));
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert_eq!(left(), 0, "an apply over the quota left its room");
        let hash = put_in(&fx, "q", b"not a history\n");
        let refused = fx.call(
            "history_apply",
            json!({"project": "q", "hash": hash, "new": true}),
        );
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(left(), 0, "a refused import left its room");
        // Rooms an older server left empty are nobody's upload.
        put_in(&fx, "r", b"x");
        let owner = std::fs::read_dir(&rooms)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name()
            .into_string()
            .unwrap();
        let owner = owner.strip_suffix(".r").unwrap();
        for n in 0..crate::gitupload::NEW_PENDING_MAX {
            std::fs::create_dir(rooms.join(format!("{owner}.gone{n}"))).unwrap();
        }
        put_in(&fx, "s", b"x");
    }

    #[test]
    fn a_deleted_project_leaves_no_room_behind() {
        let fx = fixture();
        let rooms = fx.server.home.join("uploads").join(super::ROOMS);
        let left = || std::fs::read_dir(&rooms).map_or(0, |d| d.count());
        for n in 0..=crate::gitupload::NEW_PENDING_MAX {
            let name = format!("p{n}");
            fx.ok("project_create", json!({"project": name}));
            put_in(&fx, &name, b"waits\n");
            fx.ok("project_delete", json!({"project": name, "confirm": name}));
            assert_eq!(left(), 0, "deleting {name} left its room");
        }
        put_in(&fx, "new", b"x");
    }

    #[test]
    fn what_waits_of_a_history_may_pass_the_quota_that_what_enters_does_not() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let project = fx.server.project("p").unwrap();
        let quota = 2 * 1024 * 1024;
        project.set_quota(Some(quota)).unwrap();
        // What a history brings and never enters, as its trees: here, contents nobody names.
        for n in 0..4u8 {
            put(&fx, &vec![n; 1 << 20]);
        }
        assert!(super::waiting_bytes(&fx.server.home, "p") > quota);
        let added = apply(&fx, None, &[&one]);
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(project.store.tip().0, 2);
    }

    #[test]
    fn a_history_whose_head_only_changes_a_secret_enters_nothing_and_later_ones_follow() {
        let fx = fixture();
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        fx.ok("project_create", json!({"project": "p"}));
        let first = apply(&fx, None, &[&one]);
        assert_eq!(first["ok"], true, "{first}");
        let tx = first["result"]["tx"].clone();
        let secret = commit(&fx, ".env", "KEY=invented\n", "only the secret");
        for _ in 0..2 {
            let again = apply(&fx, Some(&one), &[&secret]);
            assert_eq!(again["result"]["tx"], tx, "{again}");
        }
        let three = commit(&fx, "a.txt", "dos\n", "tres");
        let added = apply(&fx, Some(&one), &[&secret, &three]);
        assert_eq!(added["result"]["tx"], tx.as_u64().unwrap() + 1, "{added}");
    }

    #[test]
    fn a_history_converted_by_the_client_enters_with_the_uploader_as_author() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "src/a.txt", "uno\n", "uno");
        let two = commit(
            &fx,
            "b.txt",
            "dos\n",
            "dos\n\nJig-Agent: otro\nJig-Human: Eva",
        );
        let asked = json!({"project": "p", "commits": [one, two]});
        let empty = fx.ok("history_base", asked.clone());
        assert_eq!(empty["pristine"], true, "{empty}");
        assert_eq!(empty["base"], Value::Null, "{empty}");

        let added = apply(&fx, None, &[&one, &two]);
        assert_eq!(added["result"]["tx"], 3, "{added}");
        let record = fx
            .server
            .project("p")
            .unwrap()
            .store
            .record(TxId(3))
            .unwrap();
        assert_eq!(record.author.agent, "subidor", "not what the message says");
        assert_ne!(record.author.human.as_deref(), Some("Eva"));
        let git = record.dossier.git.unwrap();
        assert_eq!(git.commit, two);
        assert!(
            git.author.starts_with("Ana <ana@example.com> "),
            "{}",
            git.author
        );
        let found = fx.ok("history_base", asked);
        assert_eq!(found["base"], json!({"commit": two, "tx": 3}), "{found}");

        fx.git(&["rm", "-q", "src/a.txt"]);
        let three = commit(&fx, "c.txt", "tres\n", "tres");
        let next = apply(&fx, Some(&two), &[&three]);
        assert_eq!(next["result"]["tx"], 4, "{next}");
        let tree = fx.server.project("p").unwrap().tip_state().unwrap().1;
        let paths: Vec<&str> = tree.entries.keys().map(|p| p.as_str()).collect();
        assert_eq!(paths, ["b.txt", "c.txt"]);
        let again = apply(&fx, Some(&two), &[&three]);
        assert_eq!(again["result"]["up_to_date"], true, "{again}");
    }

    #[test]
    fn what_does_not_hash_to_what_names_it_enters_nothing() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let two = commit(&fx, "a.txt", "dos\n", "dos");
        // Another content under the object name of the file.
        let mut lied = line(&fx, &one);
        let oid = fx.git(&["rev-parse", &format!("{one}:a.txt")]);
        lied["blobs"][&oid] = json!(put(&fx, b"otra cosa\n"));
        let refused = apply_lines(&fx, None, vec![lied]);
        assert_eq!(
            refused["error"]["details"]["reason"], "bad_object",
            "{refused}"
        );
        // A tree that is not the one the commit names.
        let mut cut = line(&fx, &one);
        cut["trees"] = json!([]);
        let refused = apply_lines(&fx, None, vec![cut]);
        assert_eq!(
            refused["error"]["details"]["reason"], "bad_object",
            "{refused}"
        );
        // A commit that does not follow the one before it.
        let refused = apply(&fx, None, &[&two, &one]);
        assert_eq!(
            refused["error"]["details"]["reason"], "non_fast_forward",
            "{refused}"
        );
        assert_eq!(fx.tip("p"), 1);
    }

    #[test]
    fn what_entered_jig_after_the_base_is_not_written_over() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let added = apply(&fx, None, &[&one]);
        assert_eq!(added["result"]["tx"], 2, "{added}");
        fx.ok(
            "land",
            json!({"project": "p", "agent": "otro", "motive": "en jig",
                   "files": [{"path": "a.txt", "content": "de jig\n"}]}),
        );
        let two = commit(&fx, "a.txt", "dos\n", "dos");
        let refused = apply(&fx, Some(&one), &[&two]);
        assert_eq!(
            refused["error"]["details"]["reason"], "non_fast_forward",
            "{refused}"
        );
        assert_eq!(fx.tip("p"), 3);
    }

    #[test]
    fn what_a_history_adds_goes_straight_to_a_pack_and_is_charged_as_packed() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let text = "una linea que se repite mucho\n".repeat(50_000);
        let one = commit(&fx, "grande.txt", &text, "grande");
        let project = fx.server.project("p").unwrap();
        // The content as it is would not fit; packed, it does.
        project.set_quota(Some(text.len() as u64 / 2)).unwrap();
        let added = apply(&fx, None, &[&one]);
        assert_eq!(added["ok"], true, "{added}");
        let hash = Hash::of(text.as_bytes());
        assert!(project.store.blobs().contains(&hash));
        let usage = project.store.blobs().usage();
        assert_eq!(usage.packs, 1, "{usage:?}");
        assert!(usage.loose_bytes + usage.pack_bytes < text.len() as u64 / 2);
    }

    /// Bytes of the project that count and no change names: waiting uploads and loose leftovers.
    fn left_over(fx: &Fixture) -> (u64, u64) {
        let usage = fx.ok("usage", json!({"project": "p"}));
        let of = |key: &str| {
            usage[key]
                .as_u64()
                .unwrap_or_else(|| panic!("{key}: {usage}"))
        };
        (of("upload_bytes"), of("unreferenced_bytes"))
    }

    #[test]
    fn an_upload_cut_mid_way_and_sent_again_is_billed_once() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let text = "una linea larga\n".repeat(200);
        let one = commit(&fx, "a.txt", &text, "uno");
        let two = commit(&fx, "b.txt", "dos\n", "dos");
        assert_eq!(left_over(&fx), (0, 0));
        // The cut: one object whole and another by half.
        put(&fx, &object(&fx, "commit", &one));
        let bytes = text.as_bytes();
        fx.ok(
            "history_put",
            json!({"project": "p", "hash": Hash::of(bytes).to_hex(), "offset": 0, "last": false,
                   "data": STANDARD.encode(&bytes[..bytes.len() / 2])}),
        );
        assert!(left_over(&fx).0 > bytes.len() as u64 / 2);
        let added = apply(&fx, None, &[&one, &two]);
        assert_eq!(added["result"]["tx"], 3, "{added}");
        assert_eq!(left_over(&fx), (0, 0), "nothing waits and nothing is loose");
    }

    #[test]
    fn of_two_uploads_at_once_one_enters_and_the_other_is_refused() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let base = commit(&fx, "base.txt", "base\n", "base");
        assert_eq!(apply(&fx, None, &[&base])["result"]["tx"], 2);
        let side = |name: &str| {
            fx.git(&["checkout", "-q", "-B", name, &base]);
            let lines: Vec<Value> = (0..12)
                .map(|n| {
                    let oid = commit(&fx, &format!("{name}{n}.txt"), name, name);
                    line(&fx, &oid)
                })
                .collect();
            let mut lines = lines;
            lines[0]["base"] = json!(put(&fx, &object(&fx, "commit", &base)));
            let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
            put(&fx, text.as_bytes())
        };
        let (ana, eva) = (side("ana"), side("eva"));
        // The same identity applies one upload at a time: the one told to come back does.
        let send = |hash: &str| loop {
            let reply = fx
                .server
                .handle_value(json!({"id": "", "op": "history_apply",
                "args": {"project": "p", "hash": hash}}));
            if reply["error"]["details"]["reason"] != "apply_busy" {
                break reply;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let (first, second) = std::thread::scope(|s| {
            let other = s.spawn(|| send(&eva));
            (send(&ana), other.join().unwrap())
        });
        let (won, lost) = match first["ok"] == true {
            true => (&first, &second),
            false => (&second, &first),
        };
        assert_eq!(won["result"]["tx"], 14, "{first} {second}");
        assert_eq!(
            lost["error"]["details"]["reason"], "non_fast_forward",
            "{first} {second}"
        );
        assert_eq!(fx.tip("p"), 14);
        let tree = fx.server.project("p").unwrap().tip_state().unwrap().1;
        assert_eq!(tree.len(), 13, "the base and one side");
        assert_eq!(left_over(&fx), (0, 0));
    }

    /// What happens between the first step of an upload and the next one.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Meanwhile {
        Expires,
        Revoked,
        Frozen,
    }

    fn meanwhile<T>(fx: &Arc<Fixture>, what: Meanwhile, f: impl FnOnce() -> T) -> T {
        let server = Arc::clone(fx);
        let asked = AtomicUsize::new(0);
        let check = move || {
            let n = asked.fetch_add(1, Ordering::SeqCst);
            if n == 1 && what == Meanwhile::Frozen {
                let until = crate::util::now_ms() + 600_000;
                server.ok("freeze_set", json!({"project": "p", "until_ms": until}));
            }
            match what {
                _ if n == 0 => None,
                Meanwhile::Expires => Some("token_expired"),
                Meanwhile::Revoked => Some("token_revoked"),
                Meanwhile::Frozen => None,
            }
        };
        crate::writer::with_token(check, f)
    }

    #[test]
    fn an_upload_enters_whole_or_not_at_all_whatever_happens_to_its_token() {
        for bundle in [false, true] {
            for what in [Meanwhile::Expires, Meanwhile::Revoked, Meanwhile::Frozen] {
                let fx = Arc::new(fixture());
                fx.ok("project_create", json!({"project": "p"}));
                let base = commit(&fx, "base.txt", "base\n", "base");
                // A bundle is followed from a commit the server has seen in one.
                let entered = if bundle {
                    fx.upload("p", "main", false)
                } else {
                    apply(&fx, None, &[&base])
                };
                assert_eq!(entered["result"]["tx"], 2, "{entered}");
                let oids: Vec<String> = ["a", "b", "c"]
                    .iter()
                    .map(|n| commit(&fx, &format!("{n}.txt"), n, n))
                    .collect();
                let reply = if bundle {
                    meanwhile(&fx, what, || fx.upload("p", "main", false))
                } else {
                    let mut lines: Vec<Value> = oids.iter().map(|o| line(&fx, o)).collect();
                    lines[0]["base"] = json!(put(&fx, &object(&fx, "commit", &base)));
                    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
                    let hash = put(&fx, text.as_bytes());
                    meanwhile(&fx, what, || {
                        fx.call("history_apply", json!({"project": "p", "hash": hash}))
                    })
                };
                let case = format!("bundle={bundle} {what:?}: {reply}");
                if what == Meanwhile::Expires {
                    assert_eq!(reply["result"]["tx"], 5, "{case}");
                    assert_eq!(fx.tip("p"), 5, "{case}");
                } else {
                    let reason = match what {
                        Meanwhile::Frozen => "frozen",
                        _ => "token_revoked",
                    };
                    assert_eq!(reply["error"]["details"]["reason"], reason, "{case}");
                    assert_eq!(fx.tip("p"), 2, "{case}");
                }
            }
        }
    }

    /// What a client does before it applies: it asks which contents the server lacks.
    fn asks(fx: &Fixture, lines: &[Value], file: &str) {
        let mut hashes = vec![file.to_string()];
        for l in lines {
            hashes.extend(l["commit"].as_str().map(String::from));
            hashes.extend(l["base"].as_str().map(String::from));
            hashes.extend(
                (l["trees"].as_array().into_iter().flatten())
                    .chain(l["blobs"].as_object().into_iter().flat_map(|b| b.values()))
                    .filter_map(|v| v.as_str().map(String::from)),
            );
        }
        let reply = fx.ok("history_missing", json!({"project": "p", "hashes": hashes}));
        assert_eq!(reply["missing"], json!([]), "{reply}");
    }

    #[test]
    fn two_uploads_under_way_share_what_they_have_in_common() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let base = commit(&fx, "base.txt", "base\n", "base");
        assert_eq!(apply(&fx, None, &[&base])["result"]["tx"], 2);
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let two = commit(&fx, "b.txt", "dos\n", "dos");
        let under_way = |oid: &str, follows: &str| {
            let mut l = line(&fx, oid);
            l["base"] = json!(put(&fx, &object(&fx, "commit", follows)));
            let file = put(&fx, format!("{l}\n").as_bytes());
            asks(&fx, &[l], &file);
            file
        };
        let first = under_way(&one, &base);
        let second = under_way(&two, &one);
        for (hash, tx) in [(first, 3), (second, 4)] {
            let reply = fx.call("history_apply", json!({"project": "p", "hash": hash}));
            assert_eq!(reply["result"]["tx"], tx, "{reply}");
        }
        assert_eq!(left_over(&fx), (0, 0));
    }

    /// An upload of `bot` under way: every content of one commit and its history file.
    fn under_way_of_bot(fx: &Fixture) -> (String, Value) {
        let text = "uno\n";
        let hash = Hash::of(text.as_bytes()).to_hex();
        let put = as_bot(
            fx,
            "history_put",
            json!({"project": "p", "hash": hash, "offset": 0, "last": true,
                   "data": STANDARD.encode(text)}),
        );
        assert_eq!(put["result"]["stored"], true, "{put}");
        let asked = json!({"project": "p", "hashes": [hash]});
        (hash, asked)
    }

    fn as_bot(fx: &Fixture, op: &str, args: Value) -> Value {
        fx.server.handle_value(
            json!({"id": "", "op": op, "args": args, "caller": {"id": "bot", "act_as": []}}),
        )
    }

    fn unused_for(fx: &Fixture, hours: u64) {
        for room in std::fs::read_dir(super::rooms(&fx.server.home)).unwrap() {
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
            let dir = std::fs::File::open(room.unwrap().path()).unwrap();
            dir.set_modified(at).unwrap();
        }
    }

    #[test]
    fn an_upload_waits_a_day_for_its_owner_and_says_why_it_is_gone() {
        for (end, why) in [
            ("expired", "caducó"),
            ("revoked", "revocación"),
            ("frozen", "congelado"),
        ] {
            let fx = fixture();
            fx.ok("project_create", json!({"project": "p"}));
            let (hash, asked) = under_way_of_bot(&fx);
            unused_for(&fx, 2);
            let there = as_bot(&fx, "history_missing", asked.clone());
            assert_eq!(there["result"]["missing"], json!([]), "{end}: {there}");
            match end {
                "expired" => unused_for(&fx, 25),
                "revoked" => {
                    let now = crate::util::now_ms() / 1000;
                    fx.ok("token_revoke", json!({"sub": "bot", "before": now}));
                }
                _ => {
                    let until = crate::util::now_ms() + 600_000;
                    fx.ok("freeze_set", json!({"project": "p", "until_ms": until}));
                }
            }
            if end == "expired" {
                // Any question about the project's uploads cleans up.
                fx.ok("usage", json!({"project": "p"}));
            }
            assert_eq!(left_over(&fx).0, 0, "{end}");
            let applied = as_bot(&fx, "history_apply", json!({"project": "p", "hash": hash}));
            let said = applied["error"]["message"].as_str().unwrap_or("");
            assert!(said.contains(why), "{end}: {applied}");
        }
    }

    #[test]
    fn new_projects_under_way_do_not_wait_for_each_other() {
        let fx = fixture();
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let started = |project: &str| {
            let line = line_in(&fx, project, &one);
            put_in(&fx, project, format!("{line}\n").as_bytes())
        };
        let apply = |project: &str, hash: &str| {
            let args = json!({"project": project, "new": true, "hash": hash});
            fx.call("history_apply", args)
        };
        // `p` is left half done; `q` and `r` go on meanwhile.
        let kept = put_in(&fx, "p", &object(&fx, "commit", &one));
        let (q, r) = (started("q"), started("r"));
        assert_eq!(apply("q", &q)["result"]["tx"], 1);
        assert_eq!(apply("r", &r)["result"]["tx"], 1);
        // Tried again under its name, `p` still has what was sent.
        let asked = json!({"project": "p", "new": true, "hashes": [kept]});
        assert_eq!(fx.ok("history_missing", asked)["missing"], json!([]));
        let p = started("p");
        assert_eq!(apply("p", &p)["result"]["tx"], 1);
    }

    #[test]
    fn a_history_makes_a_project_that_does_not_exist() {
        let fx = fixture();
        let one = commit(
            &fx,
            "a.txt",
            "uno\n",
            "uno\n\nJig-Agent: falso\nJig-Human: Jefa\nJig-Responsible: jefa",
        );
        let two = commit(&fx, "node_modules/x.js", "x\n", "dos");
        let lines: Vec<Value> = [&one, &two].iter().map(|oid| line(&fx, oid)).collect();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let hash = put(&fx, text.as_bytes());
        let apply = || {
            fx.server
                .handle_value(json!({"id": "alta", "op": "history_apply",
                "args": {"project": "p", "new": true, "hash": hash, "agent": "subidor"}}))
        };
        let made = apply();
        assert_eq!(made["result"]["tx"], 2, "{made}");
        assert_eq!(made["result"]["excluded_count"], 1, "{made}");
        assert_eq!(made["result"]["excluded"][0]["commit"], two, "{made}");
        let store = &fx.server.project("p").unwrap().store;
        // A forged trailer is only what Git says: the author and the responsible are the uploader's.
        let first = store.record(TxId(1)).unwrap();
        assert_eq!(first.author.agent, "subidor");
        assert_eq!(first.author.human, None);
        assert_eq!(first.author.responsible, None);
        let said = first.dossier.git.unwrap().claimed.unwrap();
        assert_eq!(said.agent.as_deref(), Some("falso"));
        assert_eq!(said.human.as_deref(), Some("Jefa"));
        assert_eq!(
            store.record(TxId(2)).unwrap().dossier.git.unwrap().commit,
            two
        );
        assert_eq!(
            apply()["result"]["tx"],
            2,
            "the same request answers the same"
        );
        assert_eq!(left_over(&fx).0, 0);
        std::fs::remove_dir_all(fx.repo.path().join("node_modules")).unwrap();
        let three = commit(&fx, "c.txt", "c\n", "tres");
        let added = apply_lines(&fx, Some(&two), vec![line(&fx, &three)]);
        assert_eq!(added["result"]["tx"], 3, "{added}");
    }

    #[test]
    fn a_secret_in_the_history_is_left_out_and_named_and_the_rest_enters() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let two = commit(&fx, ".env", "X=1\n", "dos");
        let three = commit(&fx, ".env.example", "X=\n", "tres");
        // Into an empty project, and onto one that already holds history.
        let added = apply(&fx, None, &[&one]);
        assert_eq!(added["result"]["tx"], 2, "{added}");
        let added = apply(&fx, Some(&one), &[&two, &three]);
        assert_eq!(added["ok"], true, "{added}");
        let left = &added["result"]["excluded"];
        assert_eq!(left.as_array().map(Vec::len), Some(1), "{added}");
        assert_eq!(left[0]["path"], ".env", "{added}");
        assert_eq!(left[0]["commit"], two, "{added}");
        assert_eq!(left[0]["exposed_in_git"], true, "{added}");
        let store = &fx.server.project("p").unwrap().store;
        assert!(!store.blobs().contains(&Hash::of(b"X=1\n")));
        let manifest = fx.server.project("p").unwrap().tip_state().unwrap().1;
        assert!(
            manifest
                .get(&jig_types::RelPath::new(".env").unwrap())
                .is_none()
        );
        assert!(
            manifest
                .get(&jig_types::RelPath::new(".env.example").unwrap())
                .is_some()
        );
    }

    #[test]
    fn a_refused_history_leaves_neither_its_room_nor_its_contents() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        assert_eq!(apply(&fx, None, &[&one])["ok"], true);
        let two = commit(&fx, "good.txt", "invented-good\n", "dos");
        // The same name spelled two ways: no commit of jig's can hold that.
        let blob = fx.git(&["rev-parse", "HEAD:a.txt"]);
        let cached = format!("100644,{blob},A.txt");
        fx.git(&["update-index", "--add", "--cacheinfo", &cached]);
        fx.git(&["commit", "-q", "-m", "tres"]);
        let three = fx.git(&["rev-parse", "HEAD"]);
        // Refused at a later commit, after the earlier contents were stored; one content that no
        // line names waits in the room as well.
        put(&fx, b"invented-extra\n");
        let refused = apply(&fx, Some(&one), &[&two, &three]);
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(left_over(&fx), (0, 0), "{refused}");
        let store = &fx.server.project("p").unwrap().store;
        for text in ["invented-good\n", "invented-extra\n"] {
            assert!(
                !store.blobs().contains(&Hash::of(text.as_bytes())),
                "{text}"
            );
        }
    }

    #[test]
    fn a_name_that_comes_in_and_is_carried_on_is_refused_at_its_own_commit() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "dir/a.txt", "uno\n", "uno");
        assert_eq!(apply(&fx, None, &[&one])["ok"], true);
        let tip = fx.server.project("p").unwrap().store.tip();
        let blob = fx.git(&["rev-parse", "HEAD:dir/a.txt"]);
        // A second spelling of the directory comes in, and the commit after only touches another file.
        let cached = format!("100644,{blob},DIR/b.txt");
        fx.git(&["update-index", "--add", "--cacheinfo", &cached]);
        fx.git(&["commit", "-q", "-m", "dos"]);
        let two = fx.git(&["rev-parse", "HEAD"]);
        let other = format!("100644,{blob},other.txt");
        fx.git(&["update-index", "--add", "--cacheinfo", &other]);
        fx.git(&["commit", "-q", "-m", "tres"]);
        let three = fx.git(&["rev-parse", "HEAD"]);
        let refused = apply(&fx, Some(&one), &[&two, &three]);
        assert_eq!(refused["error"]["code"], "CaseCollision", "{refused}");
        assert!(refused.to_string().contains(&two[..12]), "{refused}");
        assert!(!refused.to_string().contains(&three[..12]), "{refused}");
        assert_eq!(fx.server.project("p").unwrap().store.tip(), tip);
    }

    #[test]
    fn what_jig_has_is_kept_and_deleted_only_when_git_deletes_it() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let big = "x".repeat(11 * 1024 * 1024);
        let two = commit(&fx, "a.txt", &big, "grande");
        assert_eq!(apply(&fx, None, &[&one])["ok"], true);
        let added = apply(&fx, Some(&one), &[&two]);
        assert_eq!(
            added["result"]["kept_by_filter"][0]["path"], "a.txt",
            "{added}"
        );
        assert_eq!(added["result"]["excluded"], Value::Null, "{added}");
        let path = jig_types::RelPath::new("a.txt").unwrap();
        let held = |fx: &Fixture| {
            let manifest = fx.server.project("p").unwrap().tip_state().unwrap().1;
            manifest.get(&path).map(|e| e.size)
        };
        assert_eq!(held(&fx), Some(4));
        std::fs::remove_file(fx.repo.path().join("a.txt")).unwrap();
        let three = commit(&fx, "b.txt", "b\n", "borra");
        let added = apply(&fx, Some(&one), &[&two, &three]);
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(held(&fx), None);
    }

    #[test]
    fn a_history_beyond_the_paths_of_its_token_enters_nothing() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        let one = commit(&fx, "src/a.txt", "uno\n", "uno");
        let two = commit(&fx, "b.txt", "dos\n", "dos");
        let lines = [line(&fx, &one), line(&fx, &two)];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let hash = put(&fx, text.as_bytes());
        let refused = fx
            .server
            .handle_value(json!({"id": "", "op": "history_apply",
            "path_limit": {"globs": ["src/**"], "show": true},
            "args": {"project": "p", "hash": hash, "agent": "subidor"}}));
        assert_eq!(
            refused["error"]["details"]["paths"],
            json!(["b.txt"]),
            "{refused}"
        );
        assert_eq!(fx.tip("p"), 1, "not even the commit within its paths");
    }

    /// Imports `lines` as the new project `p`.
    fn import(fx: &Fixture, lines: &[Value], args: Value) -> Value {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut asked = json!({"project": "p", "new": true, "hash": put(fx, text.as_bytes())});
        for (key, value) in args.as_object().unwrap() {
            asked[key] = value.clone();
        }
        fx.server
            .handle_value(json!({"id": "", "op": "history_apply", "args": asked}))
    }

    /// The lines of the history `oids`, oldest first: as [`line`], with each object asked of Git
    /// and uploaded once, and of each commit only the files it brings.
    fn lines_of(fx: &Fixture, oids: &[String]) -> Vec<Value> {
        let mut sent: BTreeMap<String, String> = BTreeMap::new();
        let mut send = |kind: &str, oid: &str| {
            (sent.entry(oid.to_string()))
                .or_insert_with(|| put(fx, &object(fx, kind, oid)))
                .clone()
        };
        let mut before: Vec<String> = Vec::new();
        oids.iter()
            .map(|oid| {
                let mut trees = vec![fx.git(&["rev-parse", &format!("{oid}^{{tree}}")])];
                for entry in fx.git(&["ls-tree", "-r", "-d", oid]).lines() {
                    trees.push(entry.split_whitespace().nth(2).unwrap().to_string());
                }
                let trees: Vec<String> = trees.iter().map(|id| send("tree", id)).collect();
                // The trees of the one before are read too.
                let all: Vec<String> = trees.iter().chain(&before).cloned().collect();
                before = trees;
                let mut blobs = BTreeMap::new();
                let changed = fx.git(&["diff-tree", "-r", "--root", "--no-commit-id", oid]);
                for entry in changed.lines() {
                    let id = entry.split_whitespace().nth(3).unwrap();
                    blobs.insert(id.to_string(), send("blob", id));
                }
                json!({"commit": send("commit", oid), "trees": all, "blobs": blobs})
            })
            .collect()
    }

    /// `len` bytes that no compression shrinks.
    fn noise(len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut block = Hash::of(b"noise");
        while out.len() < len {
            out.extend_from_slice(&block.0);
            block = Hash::of(&block.0);
        }
        out.truncate(len);
        out
    }

    /// Seventy commits, each one growing a file and adding another.
    fn long_history(fx: &Fixture) -> Vec<String> {
        let mut log = String::new();
        (0..70)
            .map(|n| {
                log.push_str(&format!("linea numero {n} del registro que crece\n").repeat(4));
                std::fs::write(fx.repo.path().join("registro.txt"), &log).unwrap();
                commit(fx, &format!("f{n}.txt"), &format!("archivo {n}\n"), "paso")
            })
            .collect()
    }

    #[test]
    fn an_import_with_history_leaves_nothing_loose_and_reads_as_git() {
        let fx = fixture();
        let oids = long_history(&fx);
        let made = import(&fx, &lines_of(&fx, &oids), json!({}));
        assert_eq!(made["result"]["tx"], 70, "{made}");
        let project = fx.server.project("p").unwrap();
        let blobs = project.store.blobs();
        let usage = blobs.usage();
        assert_eq!((usage.loose_count, usage.packs), (0, 2), "{usage:?}");
        assert!(blobs.list_records(std::time::Duration::ZERO).is_empty());
        for (n, oid) in oids.iter().enumerate() {
            let record = project.store.record(TxId(n as u64 + 1)).unwrap();
            let tree = project.store.read_manifest(&record.manifest).unwrap();
            assert_eq!(tree.len(), n + 2);
            for (path, entry) in &tree.entries {
                let there = object(&fx, "blob", &format!("{oid}:{}", path.as_str()));
                assert_eq!(
                    blobs.read(&entry.hash).unwrap(),
                    there,
                    "@{} {path:?}",
                    n + 1
                );
            }
        }
        assert_eq!(blobs.verify_all().problems, Vec::<String>::new());
    }

    #[test]
    fn what_the_filter_is_bound_to_leave_out_does_not_make_the_pack_be_written_twice() {
        let fx = fixture();
        let program = format!("\u{7f}ELF{}", "codigo".repeat(40));
        let heavy = "datos que pesan mas de lo que se admite\n".repeat(100);
        let left_out = [
            ("herramienta", program.as_str()),
            ("datos.csv", heavy.as_str()),
            (".DS_Store", "indice de carpeta"),
            ("node_modules/dep/index.js", "module.exports = 1\n"),
        ];
        let mut oids = vec![commit(
            &fx,
            "jig.toml",
            "[land]\nmax_file_bytes = 2000\n",
            "reglas",
        )];
        oids.extend(long_history(&fx));
        for (path, text) in left_out {
            let file = fx.repo.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
            fx.git(&["add", "-f", path]);
        }
        oids.push(commit(&fx, "leeme.txt", "esto si entra\n", "de todo"));
        let before = super::REWRITTEN.get();
        let made = import(&fx, &lines_of(&fx, &oids), json!({}));
        assert_eq!(made["ok"], true, "{made}");
        assert_eq!(super::REWRITTEN.get(), before);
        let project = fx.server.project("p").unwrap();
        let (_, tip) = project.store.tip_manifest_shared().unwrap();
        let blobs = project.store.blobs();
        for (path, text) in left_out {
            let path = jig_types::RelPath::new(path).unwrap();
            assert!(tip.get(&path).is_none(), "{path:?} entered");
            assert!(!blobs.contains(&Hash::of(text.as_bytes())), "{path:?}");
        }
        assert_eq!((blobs.usage().loose_count, blobs.usage().packs), (0, 2));
    }

    #[test]
    fn what_a_filter_leaves_out_of_an_import_is_in_no_file_of_the_project() {
        let fx = fixture();
        let mut oids = vec![commit(
            &fx,
            "jig.toml",
            "[scan]\nkeys = \"block\"\n",
            "reglas",
        )];
        oids.extend(long_history(&fx));
        // A version with a key between two without: each one a delta against the one before.
        let clean = "notas sin nada que ocultar, repetidas\n".repeat(20);
        let marker = "-----BEGIN ".to_string() + "PRIVATE KEY-----\nAAAAprueba\n";
        let keyed = format!("{clean}{marker}");
        let after = format!("{clean}una mas\n");
        for text in [&clean, &keyed, &after] {
            oids.push(commit(&fx, "notas.txt", text, "notas"));
        }
        // As the client sends them: records, the later ones against the version before.
        let mut encoder = jig_store::RecordEncoder::new().unwrap();
        let mut lot = Vec::new();
        let mut before: Option<(Hash, &[u8])> = None;
        for text in [&clean, &keyed, &after] {
            let hash = Hash::of(text.as_bytes());
            let record = encoder.encode(text.as_bytes(), before).unwrap();
            lot.push(u8::from(record.base.is_some()) | (u8::from(record.zstd) << 1));
            lot.extend_from_slice(&hash.0);
            if let Some(base) = record.base {
                lot.extend_from_slice(&base.0);
            }
            lot.extend_from_slice(&record.size.to_le_bytes());
            lot.extend_from_slice(&(record.payload.len() as u32).to_le_bytes());
            lot.extend_from_slice(&record.payload);
            before = Some((hash, text.as_bytes()));
        }
        fx.ok(
            "history_pack",
            json!({"project": "p", "new": true, "data": STANDARD.encode(lot)}),
        );
        let before = super::REWRITTEN.get();
        let made = import(&fx, &lines_of(&fx, &oids), json!({"takes_secrets": true}));
        assert_eq!(made["ok"], true, "{made}");
        // A key is only known by looking inside: the pack is written again.
        assert_eq!(super::REWRITTEN.get(), before + 1);
        let kept = made["result"]["kept_by_filter"].as_array().unwrap();
        assert_eq!(kept.len(), 1, "{made}");
        let project = fx.server.project("p").unwrap();
        let blobs = project.store.blobs();
        let secret = Hash::of(keyed.as_bytes());
        assert!(!blobs.contains(&secret), "the version with the key stayed");
        for file in files_under(&fx.server.home.join("projects")) {
            let bytes = std::fs::read(&file).unwrap();
            assert!(
                !bytes.windows(10).any(|w| w == b"AAAAprueba"),
                "the key is in {}",
                file.display()
            );
        }
        // What was a delta against it reads as it is.
        assert_eq!(
            blobs.read(&Hash::of(after.as_bytes())).unwrap(),
            after.as_bytes()
        );
        assert_eq!(blobs.verify_all().problems, Vec::<String>::new());
    }

    #[test]
    fn an_import_is_held_to_its_quota_by_what_it_takes_packed() {
        let fx = fixture();
        let big = noise(2 << 20);
        std::fs::write(fx.repo.path().join("ruido.bin"), &big).unwrap();
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let lines = vec![line(&fx, &one)];
        let left = || files_under(&fx.server.home.join("projects")).len();
        let refused = import(&fx, &lines, json!({"quota_bytes": 1 << 20}));
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert_eq!(left(), 0, "nothing of the refused import stays");
        // Too little to be a pack, and over the quota all the same.
        let fx = fixture();
        let one = commit(&fx, "a.txt", "uno\n", "uno");
        let lines = vec![line(&fx, &one)];
        let refused = import(&fx, &lines, json!({"quota_bytes": 10}));
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        // More than the quota as it is, less packed.
        let fx = fixture();
        let text = "una linea que se repite mucho\n".repeat(80_000);
        let one = commit(&fx, "grande.txt", &text, "grande");
        let lines = vec![line(&fx, &one)];
        let made = import(&fx, &lines, json!({"quota_bytes": 1 << 20}));
        assert_eq!(made["ok"], true, "{made}");
    }

    #[test]
    fn a_damaged_content_enters_no_pack_and_leaves_no_project() {
        let fx = fixture();
        let text = "contenido que se va a estropear\n";
        let one = commit(&fx, "a.txt", text, "uno");
        let lines = vec![line(&fx, &one)];
        let room = std::fs::read_dir(fx.server.home.join("uploads").join(super::ROOMS))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let log = room.path().join("objects");
        let mut bytes = std::fs::read(&log).unwrap();
        let at = bytes
            .windows(text.len())
            .position(|w| w == text.as_bytes())
            .unwrap();
        bytes[at] ^= 1;
        std::fs::write(&log, bytes).unwrap();
        let refused = import(&fx, &lines, json!({}));
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(
            files_under(&fx.server.home.join("projects")),
            Vec::<std::path::PathBuf>::new()
        );
        assert!(fx.server.project("p").is_err());
    }
}

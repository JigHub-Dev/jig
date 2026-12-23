//! A project cloned from a server (P16 §4): the trunk is the server's and this is a replica of it.
//!
//! It lives in the home of that server, `~/.jig/remotes/<server>/`, apart from this machine's own projects
//! and served by a `jigd` of its own that `jig` starts when needed. Working folders, photos, `sync` and the
//! conflict marks are the ordinary ones. The differences:
//!
//! * only [`Project::pull`] writes the replica's trunk, with what the server says entered;
//! * `land` sends the folder's change with what it started from, and the server joins it;
//! * the request is saved in the folder before it is sent, so a lost answer is asked again with the same
//!   id and nothing enters twice;
//! * history is not copied: `clone` brings the tree of the tip, and `log`, `diff` and the rest are asked
//!   to the server;
//! * without a session (`jig login`) a copy of a public project reads and syncs as anybody does, and
//!   `land` is refused; after logging in, the same copy lands.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::remote::{Remote, forget_local_reasons, has_session, server_url};
use jig_store::Store;
use jig_types::{
    Author, Change, ChangeOp, Dossier, Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, TxId,
    TxKind, TxRecord,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::project::{FolderCtx, Project};
use crate::server::Server;
use crate::trust::SERVER_FILE;
use crate::util::{Args, Result, now_ms};

/// What a copy asks the server without a session. Anything else writes, and needs one.
const PUBLIC_READS: [&str; 10] = [
    "trunk_tree",
    "trunk_records",
    "trunk_blobs",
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
const PENDING_FILE: &str = ".jig/pending.json";
/// How long a copy waits for a turn on a busy server.
const BUSY_WAIT: Duration = Duration::from_secs(300);
/// Contents bigger than this, and whatever comes once a request carries `INLINE_TOTAL`, go ahead
/// with `blob_put` and the `land` names them by hash.
const INLINE_FILE: u64 = 64 * 1024;
const INLINE_TOTAL: u64 = 1024 * 1024;
/// The size of each part of an upload.
const PART: usize = 2 * 1024 * 1024;
/// The most contents asked for at once.
const BLOB_BATCH: usize = 500;

/// Where the trunk of a replica is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Replica {
    pub url: String,
    pub project: String,
}

/// A `land` sent and not yet answered: the exact request, and what it carries.
#[derive(Debug, Serialize, Deserialize)]
struct Pending {
    id: String,
    args: Value,
    sent: Vec<Change>,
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

/// One copy at a time: two would append the same records.
fn one_pull() -> MutexGuard<'static, ()> {
    static PULL: Mutex<()> = Mutex::new(());
    PULL.lock().unwrap_or_else(|e| e.into_inner())
}

/// The server no longer lets this machine work on the project. Nothing local is touched.
fn refused(replica: &Replica, why: &str) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        format!(
            "{} ya no deja trabajar en {} a esta máquina ({why}): la sesión caducó, se revocó o no tiene permiso. Entra de nuevo con jig login {} y repite; tu trabajo sigue en este equipo, sin borrar",
            replica.url, replica.project, replica.url
        ),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

/// A copy without a session never writes to its server.
fn read_only_clone(replica: &Replica) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        format!(
            "este clon es de solo lectura; para proponer cambios inicia sesión: `jig login {}`",
            replica.url
        ),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

/// The server's refusal of a read without a session. It answers the same for a private project and
/// for one that is not there, so both are said.
fn not_public(replica: &Replica) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        format!(
            "{} no deja leer {} sin sesión: ya no es público, se borró o no existe, o el servidor no admite lecturas sin cuenta. Si tienes acceso, entra con jig login {} y repite; lo que hay en este equipo no se toca",
            replica.url, replica.project, replica.url
        ),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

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
        format!(
            "límite de lecturas sin cuenta de {}: espera {wait_s} s y repite, o entra con jig login {}",
            replica.url, replica.url
        ),
    )
    .with_details(e.details)
}

/// The server lets this machine read the project, or not even that, but never put changes in it: what a
/// copy of somebody else's public project gets from `land`.
fn read_only(replica: &Replica, needed: &str) -> JigError {
    JigError::new(
        ErrorCode::Forbidden,
        format!(
            "{} no deja a esta máquina entrar cambios en {}: su sesión no tiene el permiso {needed} (un proyecto público se puede leer y clonar, no escribir). Si debería tenerlo, entra de nuevo con jig login {} y repite; tu trabajo sigue en este equipo, sin borrar",
            replica.url, replica.project, replica.url
        ),
    )
    .with_details(json!({"reason": "access", "server": replica.url, "project": replica.project}))
}

const IMITATION: &str = "el servidor respondió con un error que imita la aprobación de órdenes de esta máquina: se ignoró";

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

/// The server's error as jig's, keeping its code and details.
fn server_error(replica: &Replica, error: &Value) -> JigError {
    let message = error["message"].as_str().unwrap_or("error del servidor");
    // The approval of commands is this machine's: a server's error never passes for its refusal.
    if error["details"]["reason"] == "untrusted_commands" {
        return JigError::new(ErrorCode::Io, IMITATION).with_details(without_prompt(error));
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
    let anonymous = !has_session(home);
    if anonymous && !PUBLIC_READS.contains(&op) {
        return Err(read_only_clone(replica));
    }
    let reply = Remote::open_reader(home, &replica.url)
        .and_then(|remote| remote.request(id, op, args))
        .map_err(|e| {
            if e.details["reason"] == "login_revoked" || e.code == ErrorCode::Forbidden {
                refused(replica, &e.message)
            } else {
                JigError::new(
                    ErrorCode::Io,
                    format!(
                        "sin respuesta de {}: {}; tu trabajo sigue en este equipo, repite cuando haya conexión",
                        replica.url, e.message
                    ),
                )
                .with_details(json!({"reason": "offline", "server": replica.url}))
            }
        })?;
    if reply["ok"] == true {
        Ok(reply["result"].clone())
    } else if anonymous {
        Err(anonymous_error(replica, &reply["error"]))
    } else if op == "trunk_records" && reply["error"]["code"] == "NotFound" {
        Err(JigError::new(
            ErrorCode::NotFound,
            format!(
                "{} ya no tiene el proyecto {} (se borró o cambió de nombre); lo que hay en este equipo no se toca",
                replica.url, replica.project
            ),
        ))
    } else {
        Err(server_error(replica, &reply["error"]))
    }
}

/// A read of the copy: waits its turn while the server serves others.
fn bulk(home: &Path, replica: &Replica, op: &str, args: &Value) -> Result<Value> {
    let started = Instant::now();
    let mut pause = Duration::from_millis(200);
    loop {
        match ask(home, replica, &request_id(), op, args) {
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

fn decode(value: &Value) -> Result<Vec<u8>> {
    STANDARD
        .decode(value.as_str().unwrap_or_default())
        .map_err(|e| JigError::corrupt(format!("el servidor envió datos ilegibles: {e}")))
}

/// The manifest of `@tx` (the server's tip without it): `(tx, manifest)`.
fn fetch_tree(home: &Path, replica: &Replica, tx: Option<u64>) -> Result<(u64, Manifest)> {
    let mut args = json!({"project": replica.project});
    if let Some(tx) = tx {
        args["tx"] = json!(tx);
    }
    let mut bytes = Vec::new();
    loop {
        let page = bulk(home, replica, "trunk_tree", &args)?;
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

/// Downloads what `tree` (the one of `@tx`) has and this store does not.
fn fetch_blobs(
    home: &Path,
    replica: &Replica,
    store: &Store,
    tx: u64,
    tree: &Manifest,
) -> Result<()> {
    let missing: Vec<String> = tree
        .entries
        .values()
        .filter(|e| e.kind != EntryKind::Dir && !store.has_content(&e.hash, e.size))
        .map(|e| e.hash.to_hex())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (mut at, mut offset, mut bytes) = (0usize, 0u64, Vec::new());
    while at < missing.len() {
        let wanted = &missing[at..missing.len().min(at + BLOB_BATCH)];
        let reply = bulk(
            home,
            replica,
            "trunk_blobs",
            &json!({"project": replica.project, "tx": tx, "hashes": wanted, "offset": offset}),
        )?;
        let before = (at, offset);
        for blob in reply["blobs"].as_array().into_iter().flatten() {
            bytes.extend(decode(&blob["data"])?);
            if let Some(next) = blob["next"].as_u64() {
                offset = next;
                break;
            }
            if store.put_bytes(&bytes)?.to_hex() != missing[at] {
                return Err(JigError::corrupt("un contenido llegó distinto del pedido"));
            }
            bytes.clear();
            offset = 0;
            at += 1;
        }
        if (at, offset) == before {
            return Err(JigError::corrupt(
                "el servidor no envió el contenido pedido",
            ));
        }
    }
    Ok(())
}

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
        motive: "(la historia está en el servidor: jig log)".into(),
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

/// The first copy: the tree of the server's tip, under the server's `@N`.
fn first_copy(home: &Path, replica: &Replica, store: &Store) -> Result<()> {
    let (tip, tree) = fetch_tree(home, replica, None)?;
    fetch_blobs(home, replica, store, tip, &tree)?;
    store.put_bytes(&[])?;
    let hash = store.put_manifest(&tree)?;
    store.sync_blobs()?;
    for id in 1..tip {
        store.append_unsynced(&placeholder(id, hash))?;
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

fn applied(mut tree: Manifest, changes: &[Change]) -> Manifest {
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
fn catch_up(home: &Path, replica: &Replica, store: &Store) -> Result<()> {
    match catch_up_once(home, replica, store) {
        Err(e) if e.details["reason"] == "tree_mismatch" => catch_up_once(home, replica, store),
        done => done,
    }
}

/// Record by record; only the contents of the new tip. Nothing is written until all of them match,
/// and a tree that differs from the one built here (a copy made before logging in, or under other
/// rules) is fetched whole.
fn catch_up_once(home: &Path, replica: &Replica, store: &Store) -> Result<()> {
    let have = store.tip().0;
    let mut args = json!({"project": replica.project, "from": have + 1});
    let mut bytes = Vec::new();
    loop {
        let page = bulk(home, replica, "trunk_records", &args)?;
        if page["tip"].as_u64().is_some_and(|tip| tip < have) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                format!(
                    "{} va por @{} y esta copia por @{have}: el servidor volvió atrás; clona de nuevo en otro hogar",
                    replica.url, page["tip"]
                ),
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
    let Some(last) = records.last().map(|r| r.id.0) else {
        return Ok(());
    };
    let mut tree = store.manifest(TxId(have))?;
    for record in &records {
        tree = applied(tree, &record.changes);
        if store.put_manifest(&tree)? != record.manifest {
            tree = fetch_tree(home, replica, Some(record.id.0))?.1;
            if store.put_manifest(&tree)? != record.manifest {
                return Err(JigError::corrupt(format!(
                    "el árbol de {} no coincide con su registro",
                    record.id
                ))
                .with_details(json!({"reason": "tree_mismatch"})));
            }
        }
    }
    fetch_blobs(home, replica, store, last, &tree)?;
    store.sync_blobs()?;
    for record in &records {
        store.append_unsynced(record)?;
    }
    store.sync_log()
}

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
    /// Where the trunk of this project is, when it is a server's.
    pub(crate) fn replica(&self) -> Option<Replica> {
        let bytes = std::fs::read(self.store.root_dir().join(REPLICA_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Brings the replica up to the server's tip; nothing for a project of this machine.
    pub(crate) fn pull(&self) -> Result<()> {
        let Some(replica) = self.replica() else {
            return Ok(());
        };
        let _one = one_pull();
        catch_up(&self.home, &replica, &self.store)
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
    pub expect: &'a [(jig_types::RelPath, u64)],
    pub dossier: &'a Dossier,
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
        if files.is_empty() {
            self.p.pull()?;
            return self.nothing_to_land(&[]);
        }
        let notes = match out.dossier.notes {
            Some(hash) => Some(String::from_utf8_lossy(&self.p.store.read(&hash)?).into_owned()),
            None => None,
        };
        let links: Vec<Value> = out
            .dossier
            .links
            .iter()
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
                "agent": self.card.agent,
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
            }),
            sent,
        };
        let mut pending = pending;
        if out.clobber_guard {
            pending.args["clobber_guard"] = json!(true);
        }
        let file = self.pending_file();
        let durable = jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        };
        jig_fs::write_atomic(&file, &serde_json::to_vec(&pending)?, durable)?;
        let answer = self.send(replica, &pending);
        // A refusal of the session answers this request, sent for the first time: nothing entered.
        // For one sent again it says nothing of the first time, and that one stays.
        if let Err(e) = &answer
            && matches!(
                e.details["reason"].as_str(),
                Some("access" | "token_expired")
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
    pub(crate) fn resume_land(
        &mut self,
        replica: &Replica,
        guarded: bool,
    ) -> Result<Option<Value>> {
        let bytes = match std::fs::read(self.pending_file()) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut pending: Pending = serde_json::from_slice(&bytes)?;
        if guarded {
            pending.args["clobber_guard"] = json!(true);
        }
        self.send(replica, &pending).map(Some)
    }

    /// Drops the saved `land`: it was answered, or its folder is being given back.
    pub(crate) fn forget_pending(&self) {
        let _ = std::fs::remove_file(self.pending_file());
    }

    fn send(&mut self, replica: &Replica, pending: &Pending) -> Result<Value> {
        // Uploaded again if the server dropped them while the `land` went unanswered.
        let answer = upload(&self.p.home, replica, &self.p.store, &pending.args)
            .and_then(|()| ask(&self.p.home, replica, &pending.id, "land", &pending.args));
        let mut response = match answer {
            Ok(response) => response,
            // No definitive answer: the same request goes again the next time.
            Err(e)
                if matches!(
                    e.code,
                    ErrorCode::Busy | ErrorCode::Unavailable | ErrorCode::Io | ErrorCode::Internal
                ) || matches!(
                    // An upload that lost its place starts over the next time.
                    e.details["reason"].as_str(),
                    Some("offset" | "hash_mismatch" | "token_expired")
                ) =>
            {
                let next = "repite jig land: se envía la misma petición y no entra dos veces";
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
                if e.details["reason"] == "merge" {
                    return Err(self.mark_clash(e)?);
                }
                return Err(e);
            }
        };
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
                current.get(&c.path) == before
            })
            .cloned()
            .collect();
        let base = applied(current, &still);
        self.set_base(&base, TxId(self.card.base_tx))?;
        self.save()?;
        self.forget_pending();
        self.p.own_client_config(&pending.sent)?;
        match self.p.pull().and_then(|()| self.sync_inner("land")) {
            Ok(_) => {}
            Err(e) => {
                response["sync_failed"] = json!(format!(
                    "el cambio entró; no se pudo traer el tronco ({}): jig sync",
                    e.message
                ));
            }
        }
        Ok(response)
    }

    /// Leaves the clash the server found marked in the folder, like a `sync` of this machine would.
    fn mark_clash(&mut self, mut e: JigError) -> Result<JigError> {
        self.p.pull()?;
        let snap = self.p.tip_state()?;
        let mut synced = self.sync_at("land", &snap)?;
        self.mark_conflicts(&mut synced, &snap)?;
        e.details["marked"] = synced["conflicts"].clone();
        // What the folder now shows says more than what the server saw: lines, and which have marks.
        if synced["conflicts"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
        {
            e.details["conflicts"] = synced["conflicts"].clone();
        }
        e.details["next"] = json!(
            "edita los tramos marcados, cierra cada archivo con jig resolve <ruta> y repite jig land"
        );
        Ok(e)
    }
}

/// What a replica never does by itself: writing its trunk or judging it is the server's business.
const SERVER_ONLY: [&str; 31] = [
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
    // A copy keeps no history: what it would write of it would be made up.
    "git_bundle",
    "git_export",
    "git_mirror",
    "graft",
    "trunk_create",
    "trunk_close",
    "mark_create",
    "mark_move",
    "mark_delete",
    "approve",
    "reject",
    "verify_now",
    "repair",
    "reapply",
    "freeze_set",
    "freeze_remove",
    "freezes",
    "git_push",
    "project_group",
    "runner_allow",
];

/// The reads of history, answered by the server when they name the project and no folder.
const HISTORY: [&str; 7] = ["log", "show", "diff", "cat", "tree", "blame", "why"];

impl Server {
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
                format!(
                    "{op}: aquí hay copias de {url}; eso se hace en el servidor: \
                     jig --server {url} runner revoke <iss-url> <sub>"
                ),
            ));
        }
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
                "runner_allow" => format!(
                    ": jig --server {url} --project {name} runner allow|deny <iss-url> <id del runner>"
                ),
                "project_group" => {
                    format!(": jig --server {url} project group {name} [<grupo>]")
                }
                "git_export" | "git_mirror" | "git_bundle" => {
                    format!(": jig --server {url} --project {name} git export <carpeta>")
                }
                _ => String::new(),
            };
            return Err(JigError::new(
                ErrorCode::Unsupported,
                format!("{op}: {name} es una copia de {url}; eso se hace en el servidor{run}"),
            ));
        }
        // Before anything is photographed or checked: without a session nothing can enter.
        if op == "land" && !has_session(&project.home) {
            return Err(read_only_clone(&replica));
        }
        if HISTORY.contains(&op) && folder.is_none() {
            // Where the caller's folder is was checked here; the server knows nothing of it.
            let mut sent = args.0.clone();
            if let Some(map) = sent.as_object_mut() {
                map.remove("from_folder");
                map.remove("folder_root");
                // Already checked against this copy, whose id is not the server's.
                map.remove("expect_project_id");
            }
            let mut answer = project.ask_server(&replica, op, &sent)?;
            // A path on the server means nothing here, and nothing here reads it.
            if let Some(map) = answer.as_object_mut() {
                map.remove("blob");
            }
            return Ok(Some(answer));
        }
        // A `sync` without the server would call a stale folder up to date.
        if op == "sync" {
            project.pull()?;
        }
        Ok(None)
    }

    /// `start` on a replica takes the server's tip; offline it starts from what there is and says so.
    pub(crate) fn pull_for_start(&self, project: &Project) -> Result<Option<Value>> {
        match project.pull() {
            Ok(()) => Ok(None),
            Err(e) if e.details["reason"] == "offline" => Ok(Some(
                json!({"code": "offline", "message": e.message, "next": "jig sync cuando haya red"}),
            )),
            Err(e) => Err(e),
        }
    }

    /// `remote_clone(url, project)`: a replica of a server's project in this home.
    pub(crate) fn remote_clone(&self, args: &Args<'_>) -> Result<Value> {
        let mut replica = Replica {
            url: server_url(args.str("url")?)?,
            project: args.str("project")?.to_string(),
        };
        if let Ok(existing) = self.project(&replica.project) {
            if existing.replica().as_ref() != Some(&replica) {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!("ya hay un proyecto {} en este hogar", replica.project),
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
        if let Some(stored) = bulk(&self.home, &replica, "trunk_tree", &asked)?["project"]
            .as_str()
            .filter(|s| s.eq_ignore_ascii_case(&replica.project))
        {
            replica.project = stored.to_string();
        }
        let staged = Store::stage(&self.home, &replica.project)?;
        std::fs::write(
            staged.dir().join(REPLICA_FILE),
            serde_json::to_vec_pretty(&replica)?,
        )?;
        self.intake.apply_entry_rules(staged.blobs());
        first_copy(&self.home, &replica, &staged)?;
        // Its content comes from another server: born off.
        jig_store::write_server_exec(staged.dir(), false, false)?;
        let tx = staged.tip().0;
        let store = staged.publish()?;
        self.serve_new_project(&replica.project, store);
        Ok(json!({"project": replica.project, "tx": tx, "already_cloned": false}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_without_a_session_says_what_the_refusal_may_be() {
        let replica = Replica {
            url: "https://a.dev".into(),
            project: "demo".into(),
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
    fn a_server_cannot_name_a_reason_that_is_this_machines() {
        let replica = Replica {
            url: "https://a.dev".into(),
            project: "demo".into(),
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
}

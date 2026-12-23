//! `history_base` and `history_apply`: the history of a repository whose Git the client ran
//! (`docs/diseno/GIT-EN-CLIENTE.md`). Nothing here runs `git`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_git::{Header, IDENT_EMAIL_MAX, IDENT_NAME_MAX, MAX_TOKEN_BYTES, Raw};
use jig_store::Store;
use jig_types::{Author, ErrorCode, Hash, JigError, RelPath, Spellings, TxId};
use ring::digest;
use serde_json::{Value, json};

use crate::gitbridge::{Build, How};
use crate::gitupload::{Source, uploader};
use crate::landfilter::{ImportScreen, Offered, check_deadline};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::server::Server;
use crate::uploads::Part;
use crate::util::{Args, Result};

/// Commits `history_base` takes in one question.
const ASKED_MAX: usize = 2000;
/// The changes only jig has that `history_base` lists.
const ONLY_LISTED: usize = 100;
/// The most bytes of the `jig.toml` of a history that are read for its filter.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// The mode Git gives a folder inside a tree.
const DIR: &str = "40000";

fn refused(code: ErrorCode, reason: &str, message: impl Into<String>) -> JigError {
    JigError::new(code, message).with_details(json!({ "reason": reason }))
}

fn bad_object(message: impl Into<String>) -> JigError {
    refused(ErrorCode::InvalidArgument, "bad_object", message)
}

fn non_fast_forward(tip: TxId) -> JigError {
    refused(
        ErrorCode::Conflict,
        "non_fast_forward",
        format!(
            "lo subido no es un avance directo del tronco (llega a @{}): trae el tronco, combina y vuelve a subir",
            tip.0
        ),
    )
}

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
const ROOMS: &str = ".history";
/// How long a room nothing was written to is kept.
const ROOM_KEEP: Duration = Duration::from_secs(3600);
/// The most contents one room holds.
const ROOM_FILES: usize = 200_000;

fn rooms(home: &Path) -> PathBuf {
    home.join("uploads").join(ROOMS)
}

fn room_of(home: &Path, owner: &str, name: &str) -> PathBuf {
    rooms(home).join(format!("{owner}.{name}"))
}

/// Bytes and files of each room, so that a part does not list every file before it.
static SIZES: LazyLock<Mutex<HashMap<PathBuf, (u64, usize)>>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn size_of(room: &Path) -> (u64, usize) {
    if let Some(known) = lock(&SIZES).get(room) {
        return *known;
    }
    let mut size = (0, 0);
    for meta in std::fs::read_dir(room)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
    {
        size = (size.0 + meta.len(), size.1 + 1);
    }
    lock(&SIZES).insert(room.to_path_buf(), size);
    size
}

/// Drops the rooms nothing was written to for an hour, and the empty ones.
fn sweep_rooms(home: &Path) {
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
            .is_some_and(|age| age > ROOM_KEEP);
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
            lock(&SIZES).remove(&entry.path());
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
    for hash in hashes {
        let _ = std::fs::remove_file(room.join(hash.to_hex()));
    }
    let _ = std::fs::remove_dir(room);
    lock(&SIZES).remove(room);
}

/// An uploaded content: in the store, or waiting in `room`. Both are checked.
fn uploaded(store: &Store, room: &Path, hash: &Hash) -> Result<Vec<u8>> {
    if store.blobs().contains(hash) {
        return store.blobs().read_verified(hash);
    }
    match std::fs::read(room.join(hash.to_hex())) {
        Ok(bytes) if Hash::of(&bytes) == *hash => Ok(bytes),
        _ => Err(refused(
            ErrorCode::NotFound,
            "unknown_blob",
            "el servidor no tiene un contenido que la subida nombra: súbelo con history_put y repite",
        )
        .with_details(json!({"reason": "unknown_blob", "missing": [hash.to_hex()]}))),
    }
}

/// A commit object, read from its bytes.
struct Commit {
    tree: String,
    parents: Vec<String>,
    header: Header,
}

fn identity(value: &str) -> Result<String> {
    let name_email = value.rsplit_once('>').map_or(value, |(head, _)| head);
    let (name, email) = name_email.split_once('<').unwrap_or((name_email, ""));
    if name.trim_end().chars().count() > IDENT_NAME_MAX || email.chars().count() > IDENT_EMAIL_MAX {
        return Err(JigError::invalid(format!(
            "un autor o confirmador pasa de {IDENT_NAME_MAX} caracteres de nombre o {IDENT_EMAIL_MAX} de correo"
        )));
    }
    Ok(value.to_string())
}

fn parse_commit(bytes: &[u8]) -> Result<Commit> {
    let unreadable = || bad_object("un commit subido no se puede leer");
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
        return Err(JigError::invalid(format!(
            "un commit tiene un mensaje de más de {MAX_TOKEN_BYTES} bytes: acórtalo"
        )));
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

/// The entries of a tree object: name to mode and object name.
fn parse_tree(mut bytes: &[u8], length: usize) -> Result<BTreeMap<String, (String, String)>> {
    let unreadable = || bad_object("un árbol subido no se puede leer");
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
        let name = std::str::from_utf8(&bytes[space + 1..nul])
            .map_err(|_| JigError::invalid("una ruta del árbol no es UTF-8"))?;
        if matches!(name, "" | "." | "..") || name.contains('/') {
            return Err(bad_object(format!(
                "{name:?}: nombre de árbol no permitido"
            )));
        }
        let id = hex(&bytes[nul + 1..nul + 1 + raw_length]);
        if entries
            .insert(name.to_string(), (mode.to_string(), id))
            .is_some()
        {
            return Err(bad_object(format!("{name}: repetido en un árbol")));
        }
        bytes = &bytes[nul + 1 + raw_length..];
    }
    Ok(entries)
}

/// The commits of a history file, whose objects were uploaded.
struct Converted<'a> {
    store: &'a Store,
    room: PathBuf,
    /// Object name of a tree to its bytes.
    trees: HashMap<String, Vec<u8>>,
    /// Object name of a file to the content uploaded for it.
    blobs: HashMap<String, Hash>,
    /// Commit object name to its tree and the one before it.
    steps: HashMap<String, (Option<String>, String)>,
}

impl Converted<'_> {
    fn tree(&self, id: Option<&str>) -> Result<BTreeMap<String, (String, String)>> {
        let Some(id) = id else {
            return Ok(BTreeMap::new());
        };
        match self.trees.get(id) {
            Some(bytes) => parse_tree(bytes, id.len()),
            None if object_name("tree", b"", id.len()) == id => Ok(BTreeMap::new()),
            None => Err(bad_object(format!("falta el árbol {id} en la subida"))),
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
                JigError::invalid("la subida cambia demasiados archivos de una vez")
                    .with_details(json!({"reason": "too_large"}))
            })?;
            let path = format!("{prefix}{name}");
            if path.len() > 4096 {
                return Err(bad_object("una ruta del árbol es demasiado larga"));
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
}

impl Source for Converted<'_> {
    fn leaves_out_secrets(&self) -> bool {
        true
    }

    fn changes(&mut self, commit: &Header, max: usize) -> Result<Vec<Raw>> {
        let (old, new) = &self.steps[&commit.sha];
        let mut budget = max.saturating_mul(4);
        let mut out = Vec::new();
        self.compare(old.as_deref(), Some(new), "", &mut budget, &mut out)?;
        if out.len() > max {
            return Err(JigError::invalid(format!(
                "un commit cambia {} archivos y entran como mucho {max}",
                out.len()
            ))
            .with_details(json!({"reason": "too_large", "max": max})));
        }
        Ok(out)
    }

    fn content(&mut self, oid: &str) -> Result<(Hash, u64)> {
        let hash = self
            .blobs
            .get(oid)
            .ok_or_else(|| bad_object(format!("falta el contenido de {oid} en la subida")))?;
        let bytes = uploaded(self.store, &self.room, hash)?;
        if object_name("blob", &bytes, oid.len()) != oid {
            return Err(bad_object(format!(
                "lo subido como {oid} no es ese objeto de Git"
            )));
        }
        Ok((self.store.put_bytes(&bytes)?, bytes.len() as u64))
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

/// The lines of a history file.
fn parse_lines(text: &[u8]) -> Result<Vec<Value>> {
    let lines = text
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(serde_json::from_slice::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| JigError::invalid(format!("archivo de historia ilegible ({e})")))?;
    if lines.is_empty() {
        return Err(JigError::invalid("el archivo de historia está vacío"));
    }
    Ok(lines)
}

fn hash_of(value: &Value) -> Result<Hash> {
    let text = value
        .as_str()
        .ok_or_else(|| JigError::invalid("el archivo de historia nombra mal un objeto"))?;
    Hash::from_hex(text)
}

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
                let bytes = self.read(name)?;
                self.trees
                    .insert(object_name("tree", &bytes, length), bytes);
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

    /// The `[land]` settings of the file `jig.toml` of the tree `root`.
    fn settings(&mut self, root: &str) -> Result<crate::settings::LandSettings> {
        let Some((mode, oid)) = self.tree(Some(root))?.remove(crate::config::CONFIG_FILE) else {
            return Ok(Default::default());
        };
        if mode == DIR || !self.blobs.contains_key(&oid) {
            return Ok(Default::default());
        }
        let (hash, size) = self.content(&oid)?;
        if size > MAX_CONFIG_BYTES {
            return Ok(Default::default());
        }
        let bytes = self.store.blobs().read_verified(&hash)?;
        Ok(
            toml::from_str::<crate::config::ProjectConfig>(&String::from_utf8_lossy(&bytes))
                .map(|c| c.land)
                .unwrap_or_default(),
        )
    }
}

impl Server {
    /// `history_base(project, commits)`: which of them the trunk can be followed from, and what
    /// entered jig after it. It reads only the records.
    pub(crate) fn history_base(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let asked: HashSet<&str> = texts(&args.0["commits"]).collect();
        if asked.len() > ASKED_MAX {
            return Err(JigError::invalid(format!(
                "'commits' admite {ASKED_MAX} confirmaciones"
            )));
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
        let project = self.room_project(args)?;
        sweep_rooms(&self.home);
        let room = room_of(&self.home, &uploader(args), args.str("project")?);
        let mut missing = Vec::new();
        for text in texts(&args.0["hashes"]) {
            let hash = Hash::from_hex(text)?;
            let stored = (project.as_ref()).is_some_and(|p| p.store.blobs().contains(&hash));
            if !stored && !room.join(hash.to_hex()).is_file() {
                missing.push(text);
            }
        }
        let mut answer = json!({"missing": missing});
        if let Some(files) = args.0["files"].as_array() {
            let (excluded, kept) = self.preview(project.as_deref(), files)?;
            answer["excluded"] = json!(excluded);
            answer["kept_by_filter"] = json!(kept);
        }
        Ok(answer)
    }

    /// Which of `files` (`{path, size, commit, head, link, deleted}`) an upload would leave out,
    /// and of which jig would keep its version, by the rules `history_apply` goes by.
    fn preview(
        &self,
        project: Option<&Project>,
        files: &[Value],
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let mut offered = Vec::new();
        for f in files {
            let text = |key: &str| f[key].as_str().unwrap_or("");
            offered.push(Offered {
                path: RelPath::new(text("path"))?,
                size: f["size"].as_u64().unwrap_or(0),
                link: f["link"] == true,
                commit: text("commit").to_string(),
                deleted: f["deleted"] == true,
                head: STANDARD
                    .decode(text("head"))
                    .map_err(|_| JigError::invalid("'head' no es base64"))?,
            });
        }
        let settings = match project {
            Some(p) => p.tip_state()?.2.land.clone(),
            None => (offered.iter().rev())
                .find(|f| f.path.as_str() == crate::config::CONFIG_FILE)
                .and_then(|f| {
                    let text = String::from_utf8_lossy(&f.head);
                    toml::from_str::<crate::config::ProjectConfig>(&text).ok()
                })
                .map(|c| c.land)
                .unwrap_or_default(),
        };
        let widens = project.map_or_else(|| self.widens_filter(), Project::widens_filter);
        let mut screen = ImportScreen::new(&settings, widens);
        screen.secrets = true;
        screen.listed = usize::MAX;
        let has = match project {
            Some(p) => p.tip_state()?.1,
            None => Default::default(),
        };
        screen.preview(&offered, &has)?;
        Ok((screen.report().1, screen.kept()))
    }

    /// `history_put(project, hash, offset, data, last, new?)`: one part of one content of a
    /// history. With `new` the project does not exist yet.
    pub(crate) fn history_put(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.room_project(args)?;
        let name = args.str("project")?;
        jig_store::validate_name(name)?;
        let part = Part::of(args)?;
        let owner = uploader(args);
        let room = room_of(&self.home, &owner, name);
        // The most this upload may hold, over what is already there.
        let (each, total) = match &project {
            Some(p) => {
                p.ensure_open()?;
                if p.store.blobs().contains(&part.hash) {
                    return Ok(json!({"stored": true}));
                }
                (p.land_max.load(Ordering::Relaxed), self.intake.import_max())
            }
            None => {
                let asked = args.0["quota_bytes"].as_u64().filter(|n| *n > 0);
                let quota = asked.or_else(|| self.default_quota(args));
                let max = self.intake.import_max();
                (self.intake.land_max(), quota.map_or(max, |q| q.min(max)))
            }
        };
        part.check_max(each)?;
        sweep_rooms(&self.home);
        let writer = crate::uploads::writer_of(&room);
        let _one = lock(&writer);
        // One project that does not exist per identity.
        if project.is_none() {
            let prefix = format!("{owner}.");
            let busy = std::fs::read_dir(rooms(&self.home))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter_map(|f| f.strip_prefix(&prefix).map(str::to_string))
                .find(|other| other != name && self.project(other).is_err());
            if let Some(other) = busy {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!(
                        "ya tienes una subida pendiente de un proyecto nuevo ({other}): termínala o espera a que caduque (una hora)"
                    ),
                )
                .with_details(json!({"reason": "upload_pending", "project": other})));
            }
        }
        std::fs::create_dir_all(&room)?;
        let (bytes, files) = size_of(&room);
        let file = part.hash.to_hex();
        if files >= ROOM_FILES && !room.join(format!("{file}.part")).exists() {
            return Err(JigError::invalid(format!(
                "una subida de historia no pasa de {ROOM_FILES} objetos"
            ))
            .with_details(json!({"reason": "too_large", "max_files": ROOM_FILES})));
        }
        let before = std::fs::metadata(room.join(format!("{file}.part"))).map(|m| m.len());
        let answer = part.store_in(&room, &file, &|more| {
            if bytes.saturating_add(more) > total {
                return Err(JigError::new(
                    ErrorCode::QuotaExceeded,
                    format!("la subida pasa de {total} bytes"),
                )
                .with_details(json!({"reason": "upload_too_large", "max": total})));
            }
            project
                .as_ref()
                .map_or(Ok(()), |p| p.check_quota_with(more))
        });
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

    /// `history_apply(project, hash, new?, allow_mass_delete?)`: the commits of the history file
    /// `hash`. On a project that exists, one `land` each, all of them checked before the first one
    /// enters; with `new`, the project is made with `@1..@N`.
    pub(crate) fn history_apply(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let hash = Hash::from_hex(args.str("hash")?)?;
        let new = args.flag("new");
        let asked = json!({"project": name, "hash": hash.to_hex()});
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
        let room = room_of(&self.home, &uploader(args), name);
        let project = self.room_project(args)?;
        // One history at a time on a project: the second one sees what the first one entered.
        let turn = (project.as_ref()).map(|p| crate::uploads::writer_of(&p.home.join(ROOMS)));
        let _turn = turn.as_deref().map(lock);
        let lines = match &project {
            Some(p) => parse_lines(&uploaded(&p.store, &room, &hash)?)?,
            None => {
                let store_less = std::fs::read(room.join(hash.to_hex()));
                let text = store_less.ok().filter(|b| Hash::of(b) == hash);
                parse_lines(&text.ok_or_else(|| {
                    refused(
                        ErrorCode::NotFound,
                        "unknown_blob",
                        "el servidor no tiene el archivo de historia: súbelo con history_put y repite",
                    )
                })?)?
            }
        };
        let outcome = match &project {
            Some(p) => self.apply_history(args, p, &room, &lines),
            None => self.create_from_history(request_id, args, &room, &lines),
        };
        // What the history named has been used or is refused. It stays to be sent again only when
        // the server was busy or failed, or something of it is missing.
        let keep = outcome.as_ref().is_err_and(|e| {
            matches!(e.code, ErrorCode::Busy | ErrorCode::Io)
                || e.details["reason"] == "unknown_blob"
        });
        if !keep {
            let used: Vec<Hash> = named_by(&lines).chain([hash]).collect();
            clear(&room, &used);
        }
        let response = outcome?;
        if project.is_some() && !request_id.is_empty() {
            let entry = LedgerEntry {
                op: "history_apply".into(),
                response: response.clone(),
                check: Some(asked),
            };
            ledger::store(&self.home, request_id, &entry, true)?;
        }
        Ok(response)
    }

    fn create_from_history(
        &self,
        request_id: &str,
        args: &Args<'_>,
        room: &Path,
        lines: &[Value],
    ) -> Result<Value> {
        let name = args.str("project")?;
        self.imports.begin(name)?;
        let outcome = self.build_from_history(request_id, args, room, lines);
        self.imports.finish(name, &outcome);
        outcome
    }

    fn build_from_history(
        &self,
        request_id: &str,
        args: &Args<'_>,
        room: &Path,
        lines: &[Value],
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
                        "sin historia se sube una sola confirmación",
                    ));
                }
                commits[0].parents.clear();
            }
            let branch = declared(args, "branch")?.unwrap_or_else(|| "main".into());
            if !source.chain(lines, &commits, None)? {
                return Err(refused(
                    ErrorCode::Conflict,
                    "non_fast_forward",
                    "lo subido no es una historia de primer padre desde su principio",
                ));
            }
            let settings = match commits.last() {
                Some(head) => source.settings(&head.tree)?,
                None => Default::default(),
            };
            let mut screen = ImportScreen::new(&settings, self.widens_filter());
            screen.deadline = Some(deadline);
            screen.secrets = true;
            screen.listed = usize::MAX;
            let author = Author {
                agent: declared(args, "agent")?.unwrap_or_else(|| "agent".into()),
                model: declared(args, "model")?,
                human: declared(args, "human")?,
                responsible: crate::caller::responsible_of(args)?,
            };
            let mut build = Build::new(&staged, screen, self.intake.tree_caps());
            let total = commits.len() as u64;
            for (commit, line) in commits.into_iter().zip(lines) {
                check_deadline(Some(deadline))?;
                let raws = source.changes(&commit.header, self.intake.tree_caps().max_changes())?;
                let how = How {
                    branch: alone.then_some(branch.as_str()),
                    uploader: Some(&author),
                    merged: texts(&line["merged"]).map(str::to_string).collect(),
                };
                build.commit(commit.header, raws, how, &mut |oid| source.content(oid))?;
                self.imports.step(name, build.commits(), total);
            }
            let mut response = build.finish(&branch, !alone, started)?;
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
            return Err(JigError::invalid(format!(
                "se suben {} confirmaciones y a un proyecto que ya existe entran como mucho {max} por vez ([intake] push_commits de jigd.toml): sube por partes",
                lines.len()
            ))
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
            return Err(JigError::invalid("el archivo de historia está vacío"));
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
        let headers = commits.into_iter().map(|c| c.header).collect();
        // `_pinned` keeps `gc` off the contents until the lands name them.
        let (mut steps, _pinned, excluded) =
            self.check_steps(args, project, names, headers, true, deadline, &mut source)?;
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
        let mut response = self.land_bundle(args, project, tip, &head, steps, deadline, true)?;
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
        let hash = Hash::of(bytes).to_hex();
        let new = fx.server.project("p").is_err();
        let parts = bytes.len().div_ceil(1 << 20).max(1);
        for (at, part) in (0..parts).map(|n| (n << 20, n + 1 == parts)) {
            let data = STANDARD.encode(&bytes[at..bytes.len().min(at + (1 << 20))]);
            fx.ok(
                "history_put",
                json!({"project": "p", "new": new, "hash": hash, "offset": at, "last": part,
                       "data": data}),
            );
        }
        hash
    }

    /// One line of the history file for `oid`: the commit, every tree of it and of its parent, and
    /// every file it has.
    fn line(fx: &Fixture, oid: &str) -> Value {
        let mut trees = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        let parents = fx.git(&["rev-list", "--parents", "-n", "1", oid]);
        for commit in parents.split(' ') {
            let root = fx.git(&["rev-parse", &format!("{commit}^{{tree}}")]);
            trees.insert(put(fx, &object(fx, "tree", &root)));
            for entry in fx.git(&["ls-tree", "-r", "-t", commit]).lines() {
                let (head, _) = entry.split_once('\t').unwrap();
                let mut part = head.split(' ').skip(1);
                let (kind, id) = (part.next().unwrap(), part.next().unwrap());
                if kind == "tree" {
                    trees.insert(put(fx, &object(fx, "tree", id)));
                } else {
                    blobs.insert(id.to_string(), put(fx, &object(fx, "blob", id)));
                }
            }
        }
        json!({"commit": put(fx, &object(fx, "commit", oid)), "trees": trees, "blobs": blobs})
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

    #[test]
    fn a_history_makes_a_project_that_does_not_exist() {
        let fx = fixture();
        let one = commit(&fx, "a.txt", "uno\n", "uno\n\nJig-Agent: falso");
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
        assert_eq!(store.record(TxId(1)).unwrap().author.agent, "subidor");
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
}

//! `gc`: space collection for one project (contract F4 §9.1), asked for by hand (`jig gc`) or by the
//! server itself (`autogc`): one path for both. Safe against crashes and against operations in
//! progress, conservative about what counts as referenced.
//!
//! The slow work (marking, writing and checking a pack) runs while the project keeps working, under a
//! write barrier of the store. The project's gate is closed only to swap the pack in and to delete, a
//! few hundred files at a time, after marking again what changed meanwhile. Only the gates of this
//! project (and its trunks) are ever closed.

// lang:file

use jig_types::{msg, tr};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{Hash, JigError, Manifest};
use serde_json::{Value, json};

use crate::batch::BATCH_ID;
use crate::card::FolderCard;
use crate::ledger::LEDGER_TTL;
use crate::project::Project;
use crate::trunks::Family;
use crate::util::{Result, busy, lock, now_ms};
use crate::verify::VERIFY_ID;

/// What `gc` may delete, and how old it must be.
#[derive(Debug, Clone)]
pub struct GcOptions {
    /// Count only; delete nothing.
    pub dry_run: bool,
    /// Blobs younger than this are never deleted.
    pub grace: Duration,
    /// Receipts older than this many days are deleted.
    pub receipts_days: u64,
    /// `.batch` and `.verify` folders unused for this many days are deleted.
    pub stale_days: u64,
    /// How long `gc` waits for the operations in progress to leave the gate before giving up with
    /// `Busy`. The gate is closed only while it waits, never for a whole verifier run.
    pub wait: Duration,
    /// Move old loose blobs into a pack, storing versions of a file as deltas (see `jig-store`'s `pack`).
    pub repack: bool,
    /// Longest chain of deltas a repack may make.
    pub max_depth: u8,
    /// Read every stored content back (loose and packed) and check it against its hash.
    pub verify: bool,
    /// The most bytes of loose blobs one repack packs; the rest wait for the next one.
    pub batch_bytes: Option<u64>,
    /// Merge the old packs into the new one. Without it only the new blobs are written, so the
    /// temporary space is the size of one batch.
    pub merge: bool,
    /// Memory for reconstructed contents while packing.
    pub cache_bytes: usize,
}

/// The most files one closing of the gate deletes, and the most time it goes on deleting before it
/// lets the waiting operations pass: whichever comes first.
const CHUNK: usize = 500;
const SLICE: Duration = Duration::from_millis(30);
/// Packed copies removed between two looks at who waits.
const STEP: usize = 16;
/// The longest one attempt to close the gate keeps newcomers waiting before it lets them pass again.
const MAX_ATTEMPT: Duration = Duration::from_millis(50);
/// What a collection that gives way does between two looks at who waits, and the longest it stands
/// aside each time: it always ends, also under lands that never stop.
const WORK: Duration = Duration::from_millis(50);
const ASIDE: Duration = Duration::from_millis(500);
/// Where what a collection learned is kept (project directory), for `usage` and `autogc`.
pub(crate) const STATE_FILE: &str = "gc-state.json";

/// What the last collection left behind.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct GcState {
    pub last_unix_ms: u64,
    /// Stored bytes of packed contents nothing referred to, which the next merge drops.
    pub unreferenced_bytes: u64,
    /// The loose copies of the tip's contents, which stay loose: not work for the next collection.
    pub tip_cache_files: u64,
    pub tip_cache_bytes: u64,
}

impl GcState {
    pub(crate) fn read(project_dir: &Path) -> GcState {
        std::fs::read(project_dir.join(STATE_FILE))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    fn write(&self, project_dir: &Path) -> Result<()> {
        jig_fs::write_atomic(
            &project_dir.join(STATE_FILE),
            &serde_json::to_vec(self)?,
            jig_fs::WriteOptions {
                mode: 0o600,
                durable: false,
            },
        )?;
        Ok(())
    }
}

/// What a collection learns that the next one can use: contents are named by their hash, so what a
/// manifest lists never changes. Without it every run read every manifest the history names (one per
/// change and per photo), and grew with it.
#[derive(Debug, Default)]
pub(crate) struct Memory {
    /// Every content a change of a trunk log names. The logs are only appended to: once read, these
    /// stay referenced (those of a deleted trunk until the server restarts). The one exception is a
    /// copy that fills in or takes out its history: it rewrites the log holding this memory's lock
    /// and empties it (`replica/full_history.rs`).
    logged: HashSet<Hash>,
    /// Of each referenced content already looked into, the entries `logged` does not cover (empty for
    /// what is not a manifest).
    /// What each manifest looked into lists, and the manifest it is kept against.
    manifests: HashMap<Hash, (Box<[Hash]>, Option<Hash>)>,
    /// Manifests read from the store.
    pub(crate) read: u64,
    /// The last record of the default trunk looked into, and its manifest.
    read_to: u64,
    last_manifest: Option<Hash>,
    /// The previous version of each content at the same path (and of each manifest): the bases a
    /// repack prefers for its deltas.
    hints: HashMap<Hash, Hash>,
    /// The hashes each state file held, while the file is the same.
    files: HashMap<PathBuf, (FileSign, Box<[Hash]>)>,
}

/// What tells whether a file is still the one that was read: inode, modification time and length.
type FileSign = (u64, i64, i64, u64);

fn sign(m: &std::fs::Metadata) -> FileSign {
    use jig_fs::os::MetadataExt;
    (m.ino(), m.mtime(), m.mtime_nsec(), m.len())
}

/// The files below `dir` (a shard or a receipts directory each) in the directories changed since
/// `since`: what is written there is renamed into place, which changes its directory.
fn files_of_changed_dirs(dir: &Path, since: SystemTime, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                if changed_since(&entry.path(), since) {
                    walk_files(&entry.path(), &|_| false, out);
                }
            }
            Ok(t) if t.is_file() => out.push(entry.path()),
            _ => {}
        }
    }
}

/// What is referenced, built in one full pass and then topped up with what changed.
#[derive(Default)]
struct Marks {
    roots: HashSet<Hash>,
    /// The tip of the first trunk already read.
    tip: u64,
    /// Records already read of each other trunk.
    extra: HashMap<String, usize>,
    /// Roots whose manifest was already looked into.
    expanded: HashSet<Hash>,
    /// When the last pass began.
    since: Option<SystemTime>,
    /// How many of the records the barrier names were looked into.
    placed: usize,
    /// Records whose base could not be read: they are asked again before anything is deleted.
    unread: Vec<Hash>,
}

/// Whether the file changed (content, or its place: a rename changes the ctime) since `since`.
fn changed_since(path: &Path, since: SystemTime) -> bool {
    use jig_fs::os::MetadataExt;
    let Ok(m) = std::fs::metadata(path) else {
        return false;
    };
    let secs = since
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Two seconds of slack for coarse timestamps.
    m.mtime().max(m.ctime()) >= i64::try_from(secs.saturating_sub(2)).unwrap_or(0)
}

/// Ends the write barrier however the collection ends.
struct Barrier<'a>(&'a jig_store::BlobStore);

impl Drop for Barrier<'_> {
    fn drop(&mut self) {
        self.0.stop_barrier();
    }
}

/// Contents that operations in progress rely on and nothing on disk names yet, each with how many
/// hold it. `gc` counts them as referenced.
#[derive(Debug, Default)]
pub(crate) struct Pins(Mutex<HashMap<Hash, usize>>);

/// Holds contents in [`Pins`] until it is dropped.
#[must_use]
pub(crate) struct Pinned {
    family: Arc<Family>,
    hashes: Vec<Hash>,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        let mut held = lock(&self.family.pins.0);
        for hash in &self.hashes {
            if let Some(count) = held.get_mut(hash) {
                *count -= 1;
                if *count == 0 {
                    held.remove(hash);
                }
            }
        }
    }
}

impl Project {
    /// Pins `hashes`. Take it inside the gate, before what proves them present is let go of.
    pub(crate) fn pin(&self, hashes: impl IntoIterator<Item = Hash>) -> Pinned {
        let hashes: Vec<Hash> = hashes.into_iter().collect();
        let mut held = lock(&self.family.pins.0);
        for hash in &hashes {
            *held.entry(*hash).or_insert(0) += 1;
        }
        drop(held);
        Pinned {
            family: Arc::clone(&self.family),
            hashes,
        }
    }

    /// Stores the manifests of `trees` and pins them with every content they list.
    pub(crate) fn pin_trees(&self, trees: &[&Manifest]) -> Result<Pinned> {
        let mut hashes = Vec::new();
        for tree in trees {
            hashes.push(self.store.put_manifest(tree)?);
            hashes.extend(tree.entries.values().map(|e| e.hash));
        }
        Ok(self.pin(hashes))
    }
}

/// The longest retention a caller may ask for (about a century): bigger values are clamped.
const MAX_DAYS: u64 = 36_500;

impl Default for GcOptions {
    fn default() -> GcOptions {
        GcOptions {
            dry_run: false,
            grace: Duration::from_secs(600),
            receipts_days: 30,
            stale_days: 7,
            wait: Duration::from_secs(30),
            repack: false,
            max_depth: jig_store::DEFAULT_MAX_DEPTH,
            verify: false,
            batch_bytes: None,
            merge: true,
            cache_bytes: usize::MAX,
        }
    }
}

/// The 64-digit hexadecimal words of `bytes` (a maximal run of exactly 64 lowercase hex digits).
pub(crate) fn hex_words(bytes: &[u8]) -> Vec<Hash> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, b) in bytes
        .iter()
        .copied()
        .chain(std::iter::once(b' '))
        .enumerate()
    {
        let hex = b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        match (hex, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                if i - s == 64
                    && let Ok(text) = std::str::from_utf8(&bytes[s..i])
                    && let Ok(hash) = Hash::from_hex(text)
                {
                    out.push(hash);
                }
                start = None;
            }
            _ => {}
        }
    }
    out
}

fn older_than(path: &Path, age: Duration) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() >= age)
}

fn json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    walk_files(dir, &|_| false, out);
}

/// Every regular file below `dir` except the directories `skip` names.
fn walk_files(dir: &Path, skip: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                if !skip(&path) {
                    walk_files(&path, skip, out);
                }
            }
            Ok(t) if t.is_file() => out.push(path),
            _ => {}
        }
    }
}

/// Every loose blob below `dir`, contents and manifest records, with where it is.
fn loose_blobs(dir: &Path, pause: &dyn Fn()) -> Result<Vec<(Hash, PathBuf)>> {
    let mut out = Vec::new();
    if dir.join("manifests").is_dir() {
        out = loose_blobs(&dir.join("manifests"), pause)?;
    }
    for shard in std::fs::read_dir(dir)?.flatten() {
        pause();
        let Some(prefix) = shard.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if prefix.len() != 2 || !shard.path().is_dir() {
            continue;
        }
        for blob in std::fs::read_dir(shard.path())?.flatten() {
            let Some(rest) = blob.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Ok(hash) = Hash::from_hex(&format!("{prefix}{rest}")) {
                out.push((hash, blob.path()));
            }
        }
    }
    Ok(out)
}

/// Files bigger than this are not searched for references (none of ours is).
const MAX_STATE_FILE: u64 = 256 * 1024 * 1024;

impl Project {
    /// The hashes a manifest blob lists (none when `hash` is some other content) and the manifest
    /// it is kept as changes against, or `None` when the content cannot be read now.
    fn listed(&self, hash: &Hash) -> Option<(Vec<Hash>, Option<Hash>)> {
        match self.store.blobs().manifest_refs(hash) {
            Ok(Some(refs)) => return Some(refs),
            Ok(None) => {}
            Err(_) => return None,
        }
        let len = self.store.blobs().size_of(hash)?;
        if len > 256 * 1024 * 1024 {
            return Some((Vec::new(), None));
        }
        let prefix = self.store.blobs().read_range(hash, 0, 11).ok()?;
        if prefix != b"{\"entries\":" {
            return Some((Vec::new(), None));
        }
        let bytes = self.store.read(hash).ok()?;
        // Every hash written in it: the entries', without building the tree.
        Some((hex_words(&bytes), None))
    }

    /// Adds to `marks` what is referenced: everything the first time, then what changed since.
    /// `pause` is called all along.
    fn mark(&self, marks: &mut Marks, memory: &mut Memory, pause: &dyn Fn()) -> Result<()> {
        let began = SystemTime::now();
        let since = marks.since.replace(began);
        let mut roots: Vec<Hash> = Vec::new();

        // Every trunk of the project counts: a content only a closed trunk refers to is still referenced.
        // The default trunk is never deleted, so what was read of it in an earlier run stays read.
        let kept = self.trunk() == jig_store::DEFAULT_TRUNK;
        if since.is_none() {
            marks.roots.extend(memory.logged.iter().copied());
            if kept {
                marks.tip = memory.read_to;
            }
        }
        let tip = self.store.tip();
        let mut logs: Vec<(bool, Vec<jig_types::TxRecord>)> = Vec::new();
        if tip.0 > marks.tip {
            logs.push((kept, self.store.records(marks.tip + 1..=tip.0)?));
            marks.tip = tip.0;
        }
        let store_dir = self.store.root_dir().to_path_buf();
        // Reading a trunk's log takes its whole length: once per run, and again only if one changed.
        let extra_changed = since.is_none_or(|since| {
            std::fs::read_dir(store_dir.join(jig_store::TRUNKS_DIR))
                .into_iter()
                .flatten()
                .flatten()
                .any(|t| changed_since(&t.path().join("log/trunk.log"), since))
                || (self.trunk() != jig_store::DEFAULT_TRUNK
                    && changed_since(&store_dir.join("log/trunk.log"), since))
        });
        if extra_changed {
            for (name, records) in self.store.extra_trunk_records()? {
                let read = marks.extra.entry(name).or_insert(0);
                let new: Vec<_> = records.into_iter().skip(*read).collect();
                *read += new.len();
                logs.push((false, new));
            }
        }
        for (kept, records) in logs {
            let mut previous_manifest = if kept { memory.last_manifest } else { None };
            let mut manifests = Vec::new();
            for record in &records {
                pause();
                manifests.push(record.manifest);
                if let Some(prev) = previous_manifest.replace(record.manifest)
                    && prev != record.manifest
                {
                    memory.hints.insert(record.manifest, prev);
                }
                if let Some(notes) = record.dossier.notes {
                    memory.logged.insert(notes);
                    marks.roots.insert(notes);
                }
                for change in &record.changes {
                    let named = match &change.op {
                        jig_types::ChangeOp::Add(e) | jig_types::ChangeOp::Delete(e) => {
                            [e.hash, e.hash]
                        }
                        jig_types::ChangeOp::Modify { from, to } => {
                            if from.hash != to.hash {
                                memory.hints.insert(to.hash, from.hash);
                            }
                            [from.hash, to.hash]
                        }
                    };
                    memory.logged.extend(named);
                    marks.roots.extend(named);
                }
            }
            // A record's manifest lists what the changes up to it name; whatever else it may list is
            // kept too, so it is looked into this once and never again.
            let mut all_read = true;
            for manifest in manifests {
                // Down the manifests it is kept against, until one already looked into.
                let mut next = Some(manifest);
                while let Some(manifest) = next.take() {
                    pause();
                    marks.roots.insert(manifest);
                    if memory.logged.contains(&manifest) {
                        break;
                    }
                    match self.listed(&manifest) {
                        Some((listed, base)) => {
                            memory.read += 1;
                            for hash in listed {
                                memory.logged.insert(hash);
                                marks.roots.insert(hash);
                            }
                            memory.logged.insert(manifest);
                            // All it lists is in `logged`: a state file that names it finds it done.
                            memory.manifests.insert(manifest, (Box::default(), None));
                            next = base;
                        }
                        None => all_read = false,
                    }
                }
            }
            if kept && all_read {
                memory.read_to = marks.tip;
                memory.last_manifest = previous_manifest;
            }
        }
        // Everything the project keeps besides the contents and the log can name a content: the cards,
        // the stat caches, the verifier's state, the approvals (a held change lives only by its photo
        // and base), the resolver's records and attempts, the settings. The scan is by directory, not
        // by a list that would have to grow with every feature (review RB1). The receipts are the
        // exception: the expired ones were deleted before the first pass.
        let receipts = self.receipts_dir();
        let mut files: Vec<PathBuf> = Vec::new();
        walk_files(
            &store_dir,
            &|dir| {
                // The logs (also those of the extra trunks, `trunks/<slug>/log`) are read as records,
                // not as text.
                dir.file_name().is_some_and(|n| n == "log")
                    || (dir.parent() == Some(store_dir.as_path())
                        && dir
                            .file_name()
                            .is_some_and(|n| n == "blobs" || n == "receipts"))
            },
            &mut files,
        );
        let requests = self.home.join("requests");
        match since {
            None => {
                json_files(&receipts, &mut files);
                json_files(&requests, &mut files);
            }
            Some(since) => {
                files_of_changed_dirs(&receipts, since, &mut files);
                files_of_changed_dirs(&requests, since, &mut files);
            }
        }
        for file in &files {
            pause();
            if since.is_some_and(|since| !changed_since(file, since)) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(file) else {
                continue;
            };
            // An answer older than this is only kept to answer a send that comes again, and it
            // says that with its own text: what it names is held no longer on its account. The
            // photo of a land that never reached its folder stays in the folder's card.
            if file.starts_with(&requests)
                && (meta.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LEDGER_TTL))
            {
                memory.files.remove(file);
                continue;
            }
            let now = sign(&meta);
            if let Some((then, known)) = memory.files.get(file)
                && *then == now
            {
                roots.extend(known.iter().copied());
            } else if meta.len() <= MAX_STATE_FILE
                && let Ok(bytes) = std::fs::read(file)
            {
                let found = hex_words(&bytes);
                roots.extend(found.iter().copied());
                memory
                    .files
                    .insert(file.clone(), (now, found.into_boxed_slice()));
            }
        }
        if since.is_none() {
            let seen: HashSet<&PathBuf> = files.iter().collect();
            memory.files.retain(|file, _| seen.contains(file));
        }
        // The receipts are filed under the content they are for.
        for dir in std::fs::read_dir(&receipts).into_iter().flatten().flatten() {
            if since.is_none_or(|since| changed_since(&dir.path(), since))
                && let Some(name) = dir.file_name().to_str()
                && let Ok(hash) = Hash::from_hex(name)
            {
                roots.push(hash);
            }
        }
        marks
            .roots
            .extend(lock(&self.family.pins.0).keys().copied());
        if since.is_none() {
            marks.roots.extend(memory.logged.iter().copied());
        }
        // A manifest's base is looked into too, so this list grows while it is walked.
        let mut at = 0;
        while let Some(&hash) = roots.get(at) {
            pause();
            at += 1;
            marks.roots.insert(hash);
            if !marks.expanded.insert(hash) {
                continue;
            }
            if let Some((known, base)) = memory.manifests.get(&hash) {
                marks.roots.extend(known.iter().copied());
                roots.extend(*base);
                continue;
            }
            let Some((mut listed, base)) = self.listed(&hash) else {
                continue;
            };
            memory.read += u64::from(!listed.is_empty());
            listed.retain(|h| !memory.logged.contains(h));
            marks.roots.extend(listed.iter().copied());
            roots.extend(base);
            memory
                .manifests
                .insert(hash, (listed.into_boxed_slice(), base));
        }
        Ok(())
    }

    /// A record nothing refers to yet (it is young, or waits for the next collection) still needs
    /// the manifests under it: they are kept while it is there. Looks at every record.
    fn keep_bases_of_records(&self, marks: &mut Marks, pause: &dyn Fn()) {
        let blobs = self.store.blobs();
        for (hash, ..) in blobs.list_records_pausing(Duration::ZERO, pause) {
            pause();
            if !marks.roots.contains(&hash) {
                self.keep_bases_of(hash, marks);
            }
        }
    }

    /// [`Project::keep_bases_of_records`] for the records written since it looked at every one, with
    /// the barrier up. What it kept stays kept, so the others have nothing to add.
    fn keep_bases_of_new_records(&self, marks: &mut Marks) {
        for hash in std::mem::take(&mut marks.unread) {
            self.keep_bases_of(hash, marks);
        }
        let new = self.store.blobs().records_placed(marks.placed);
        marks.placed += new.len();
        for hash in new {
            if !marks.roots.contains(&hash) {
                self.keep_bases_of(hash, marks);
            }
        }
    }

    fn keep_bases_of(&self, record: Hash, marks: &mut Marks) {
        let mut next = record;
        loop {
            match self.store.blobs().manifest_refs(&next) {
                Ok(Some((_, Some(base)))) if marks.roots.insert(base) => next = base,
                Ok(_) => return,
                Err(_) => return marks.unread.push(next),
            }
        }
    }

    /// The loose contents nothing refers to that were written at least `age` ago, with their sizes.
    /// Reads only.
    pub(crate) fn unreferenced(&self, age: Duration) -> Result<HashMap<Hash, u64>> {
        let mut marks = Marks::default();
        // Only reads: nothing of this is kept for a collection.
        self.mark(&mut marks, &mut Memory::default(), &|| {})?;
        let loose = loose_blobs(&self.store.root_dir().join("blobs"), &|| {})?;
        Ok(loose
            .into_iter()
            .filter(|(hash, path)| !marks.roots.contains(hash) && older_than(path, age))
            .map(|(hash, path)| {
                let size = std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
                (hash, size)
            })
            .collect())
    }

    /// Removes, of `candidates`, the loose contents nothing refers to, without waiting for their
    /// grace time: what a refused operation stored.
    pub(crate) fn sweep(&self, candidates: &HashSet<Hash>) -> Result<()> {
        self.sweep_with(candidates, None)
    }

    /// [`Project::sweep`]; `pack` holds only candidates and goes too when none is referred to.
    pub(crate) fn sweep_with(&self, candidates: &HashSet<Hash>, pack: Option<&str>) -> Result<()> {
        if candidates.is_empty() {
            return Ok(());
        }
        let wait = Duration::from_secs(10);
        let deadline = Instant::now() + wait;
        let mut memory = loop {
            match self.family.collecting.try_lock() {
                Ok(one) => break one,
                Err(TryLockError::Poisoned(one)) => break one.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(busy(
                        msg!(
                            es: "hay una limpieza de este proyecto en marcha",
                            en: "a cleanup of this project is running"
                        )
                        .get(),
                    ));
                }
            }
        };
        let siblings = self.other_trunks();
        let Some(_closed) = self.close_gates(&siblings, wait) else {
            return Err(busy(
                msg!(
                    es: "hay operaciones en curso en el proyecto",
                    en: "there are operations in progress on the project"
                )
                .get(),
            ));
        };
        jig_scan::bump_epoch();
        let mut marks = Marks::default();
        self.mark(&mut marks, &mut memory, &|| {})?;
        self.keep_bases_of_records(&mut marks, &|| {});
        let blobs = self.store.blobs();
        for hash in candidates.difference(&marks.roots) {
            blobs.remove_loose(hash)?;
        }
        if let Some(name) = pack
            && candidates.is_disjoint(&marks.roots)
        {
            blobs.drop_pack(name)?;
        }
        Ok(())
    }

    /// The other trunks of this project (P1): they make references to the same contents.
    pub(crate) fn other_trunks(&self) -> Vec<std::sync::Arc<Project>> {
        self.family
            .names()
            .into_iter()
            .filter(|n| n != self.trunk())
            .filter_map(|n| self.family.get(&n))
            .collect()
    }

    /// The contents a repack leaves loose: those of the tips, where folders are made and can share
    /// their blocks with the store. A server that only hosts packs them.
    fn tip_cache(&self, siblings: &[Arc<Project>]) -> Result<HashSet<Hash>> {
        let trunks = || std::iter::once(self).chain(siblings.iter().map(Arc::as_ref));
        let mut shares = false;
        for trunk in trunks() {
            // Not the main folder: it is the person's, wherever they keep it.
            if let Some(card) = trunk.list_cards()?.iter().find(|c| !c.main)
                && let Some(work) = Path::new(&card.path).parent()
            {
                shares = self.store.blobs().reflinks_into(work);
                break;
            }
        }
        let mut hashes = HashSet::new();
        if !shares {
            return Ok(hashes);
        }
        for trunk in trunks() {
            let (_, manifest) = trunk.store.tip_manifest_shared()?;
            hashes.extend(
                manifest
                    .entries
                    .values()
                    .filter(|e| matches!(e.kind, jig_types::EntryKind::File { .. }))
                    .map(|e| e.hash),
            );
        }
        Ok(hashes)
    }

    /// `gc(options)`: removes what nothing references.
    pub fn gc(&self, o: &GcOptions) -> Result<Value> {
        self.gc_giving_way(o, &|| false)
    }

    /// [`Project::gc`] that stands aside while `busy_now`, wherever it is long and holds nobody out.
    pub(crate) fn gc_giving_way(
        &self,
        o: &GcOptions,
        busy_now: &dyn Fn() -> bool,
    ) -> Result<Value> {
        let started = Instant::now();
        // A collection that panicked must not keep the project from being collected again.
        let mut memory = match self.family.collecting.try_lock() {
            Ok(one) => one,
            Err(TryLockError::Poisoned(one)) => one.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(busy(
                    msg!(
                        es: "ya hay una limpieza de este proyecto en marcha; vuelve a intentar jig gc en un momento",
                        en: "a cleanup of this project is already running; try jig gc again in a moment"
                    ).get(),
                ).with_next("jig gc"));
            }
        };
        // The other trunks of the project make references to the same contents (P1): their gates close too.
        let siblings = self.other_trunks();
        if !o.dry_run {
            self.ext.hooks.folders.forget_refused_photos(self)?;
            for sibling in &siblings {
                sibling.ext.hooks.folders.forget_refused_photos(sibling)?;
            }
        }
        let day = Duration::from_secs(24 * 3600);
        let receipts_age = day * o.receipts_days.min(MAX_DAYS) as u32;
        let stale_age = day * o.stale_days.min(MAX_DAYS) as u32;

        // 1. Receipts past their time.
        let mut receipts_removed = 0usize;
        let receipts = self.receipts_dir();
        let mut receipt_files = Vec::new();
        json_files(&receipts, &mut receipt_files);
        for file in receipt_files {
            let is_mark = file
                .file_name()
                .is_some_and(|n| n == super::verify::RECEIPT_MARK);
            if !is_mark && older_than(&file, receipts_age) {
                receipts_removed += 1;
                if !o.dry_run {
                    let _ = std::fs::remove_file(&file);
                }
            }
        }
        if !o.dry_run
            && let Ok(dirs) = std::fs::read_dir(&receipts)
        {
            for dir in dirs.flatten() {
                let _ = std::fs::remove_dir(dir.path()); // only succeeds when empty
            }
        }

        // The search index of a closed trunk goes: a search there builds it again.
        let mut search_indexes_removed = Vec::new();
        for trunk in std::iter::once(self).chain(siblings.iter().map(Arc::as_ref)) {
            if trunk.closed.load(std::sync::atomic::Ordering::Acquire) && trunk.has_search_index() {
                if !o.dry_run {
                    trunk.forget_search()?;
                }
                search_indexes_removed.push(trunk.trunk().to_string());
            }
        }

        // 2. From here on the store records what is stored or found present.
        let blobs_api = self.store.blobs();
        blobs_api.start_barrier();
        let _barrier = Barrier(blobs_api);
        // Whatever is long and holds nobody out gives way with it.
        let since = std::cell::Cell::new(Instant::now());
        let pause = || {
            if since.get().elapsed() < WORK {
                return;
            }
            let aside = Instant::now();
            while busy_now() && aside.elapsed() < ASIDE {
                std::thread::sleep(Duration::from_millis(5));
            }
            since.set(Instant::now());
        };
        let mut marks = Marks::default();
        self.mark(&mut marks, &mut memory, &pause)?;

        self.keep_bases_of_records(&mut marks, &pause);

        // 3. What nothing refers to. A verifier round in progress holds trees nobody else refers to
        // (the candidates of its search): what was written since it began is kept.
        let grace_now = || match lock_running_since(self) {
            Some(since_ms) => o.grace + Duration::from_millis(now_ms().saturating_sub(since_ms)),
            None => o.grace,
        };
        let grace = grace_now();
        let tip_cache = self.tip_cache(&siblings)?;
        let (mut cache_files, mut cache_bytes) = (0u64, 0u64);
        let (mut total, mut kept) = (0u64, 0u64);
        let mut candidates: Vec<(Hash, PathBuf, u64)> = Vec::new();
        let blobs = self.store.root_dir().join("blobs");
        for (hash, path) in loose_blobs(&blobs, &pause)? {
            pause();
            total += 1;
            if tip_cache.contains(&hash) {
                cache_files += 1;
                cache_bytes += std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
            }
            if marks.roots.contains(&hash) || !older_than(&path, grace) {
                kept += 1;
                continue;
            }
            let size = std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
            candidates.push((hash, path, size));
        }

        // What the folders' in-memory scan states vouch for (that unchanged contents are in the
        // store) is forgotten if any content can go: the next scan of every folder looks for all of
        // its contents again, which each land then pays. A copy that moves into a pack is still there.
        let packed_unreferenced = || {
            blobs_api.packed_stored_total(|h| {
                pause();
                !marks.roots.contains(h)
            })
        };
        let leaves = !candidates.is_empty() || (o.repack && o.merge && packed_unreferenced().0 > 0);
        if leaves && !o.dry_run {
            jig_scan::bump_epoch();
        }

        // 4. The new pack, written and checked while the project keeps working.
        let mut prepared = None;
        if o.repack {
            if !o.dry_run {
                self.store.mark_packs_allowed()?;
            }
            let roots = &marks.roots;
            let live = |h: &Hash| roots.contains(h) || blobs_api.barrier_holds(h);
            prepared = Some(blobs_api.repack_prepare(&jig_store::RepackOptions {
                grace,
                max_depth: o.max_depth,
                is_live: &live,
                keep_loose: &|h| tip_cache.contains(h),
                hints: &memory.hints,
                dry_run: o.dry_run,
                max_loose_bytes: o.batch_bytes,
                keep_old_packs: !o.merge,
                cache_bytes: o.cache_bytes,
                pause: &pause,
            })?);
        }
        probe(Stage::Packed);
        // What arrived while marking and packing is looked into before the gate closes: inside it
        // only what arrived since this pass is left.
        if !o.dry_run {
            self.mark(&mut marks, &mut memory, &pause)?;
            self.keep_bases_of_new_records(&mut marks);
            // The swap's slow parts, too.
            blobs_api.sync()?;
            if let Some(p) = prepared.as_mut() {
                blobs_api.repack_load(p);
            }
        }

        // 5. Stale verifier and batch folders, the swap and the deletions, a little at a time.
        let mut folders_removed = Vec::new();
        let mut trash: Vec<PathBuf> = Vec::new();
        let (mut removed, mut bytes) = (0u64, 0u64);
        let (mut holds, mut blocked) = (0u64, Duration::ZERO);
        if o.dry_run {
            removed = candidates.len() as u64;
            bytes = candidates.iter().map(|c| c.2).sum();
            for (id, _) in self.stale_folder_cards(stale_age) {
                if let Ok(card) = FolderCard::load(&self.cards_dir(), id) {
                    folders_removed.push(json!({"folder": id, "path": card.path}));
                }
            }
        } else {
            let mut next = 0;
            let mut first = true;
            loop {
                let Some(closed) = self.close_gates(&siblings, o.wait) else {
                    return Err(busy(
                        msg!(
                            es: "hay operaciones en curso en el proyecto; vuelve a intentar jig gc en un momento",
                            en: "there are operations in progress on the project; try jig gc again in a moment"
                        ).get(),
                    ).with_next("jig gc"));
                };
                let held = Instant::now();
                probe(Stage::Closed);
                if leaves {
                    jig_scan::bump_epoch();
                }
                self.mark(&mut marks, &mut memory, &|| {})?;
                self.keep_bases_of_new_records(&mut marks);
                let wanted = |h: &Hash| marks.roots.contains(h) || blobs_api.barrier_holds(h);
                if first {
                    for (id, card_path) in self.stale_folder_cards(stale_age) {
                        if let Ok(card) = FolderCard::load(&self.cards_dir(), id) {
                            folders_removed.push(json!({"folder": id, "path": card.path}));
                            // Moved aside now, deleted once the gate is open: a build cache can be big.
                            let folder = PathBuf::from(&card.path);
                            let aside = folder
                                .with_file_name(format!(".{id}.trash-{}", std::process::id()));
                            if std::fs::rename(&folder, &aside).is_ok() {
                                trash.push(aside);
                            }
                            let _ = std::fs::remove_file(&card_path);
                            let _ = std::fs::remove_file(
                                self.store.dir().join("cache").join(format!("{id}.json")),
                            );
                        }
                    }
                    if let Some(p) = prepared.as_mut() {
                        let keep_old = p.dropped.iter().any(&wanted);
                        blobs_api.repack_swap(p, keep_old)?;
                    }
                    first = false;
                }
                let grace = grace_now();
                let _removing = self.removing()?;
                let slice = Instant::now();
                let end = candidates.len().min(next + CHUNK);
                while next < end {
                    let (hash, path, size) = &candidates[next];
                    next += 1;
                    if wanted(hash) || !older_than(path, grace) {
                        kept += 1;
                    } else if blobs_api.unlink_loose(path).is_ok() {
                        removed += 1;
                        bytes += size;
                    }
                    if slice.elapsed() >= SLICE {
                        break;
                    }
                }
                let done = next == candidates.len();
                probe(Stage::Opening);
                drop(closed);
                holds += 1;
                blocked = blocked.max(held.elapsed());
                probe(Stage::Opened);
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // The copies the pack made redundant, with the gate open: whoever finds one gone has the
            // pack, so no land waits for this.
            if let Some(p) = prepared.as_mut() {
                loop {
                    pause();
                    let removing = self.removing()?;
                    let done = blobs_api.repack_remove(p, STEP);
                    drop(removing);
                    probe(Stage::Removed);
                    if done {
                        break;
                    }
                }
                blobs_api.repack_retire(p);
            }
        }
        for dir in trash {
            let _ = std::fs::remove_dir_all(dir);
        }
        // What nothing refers to any more is forgotten.
        let Memory {
            manifests, logged, ..
        } = &mut *memory;
        manifests.retain(|hash, _| marks.expanded.contains(hash) || logged.contains(hash));

        let (unreferenced, unreferenced_bytes) = blobs_api.packed_stored_total(|h| {
            pause();
            !marks.roots.contains(h)
        });
        if !o.dry_run {
            GcState {
                last_unix_ms: now_ms(),
                unreferenced_bytes,
                tip_cache_files: cache_files,
                tip_cache_bytes: cache_bytes,
            }
            .write(self.store.root_dir())?;
            self.apply_quota();
        }
        let pack_check = match o.verify.then(|| blobs_api.verify_all()) {
            Some(mut check) => {
                self.name_damaged(&mut check.problems)?;
                Some(check)
            }
            None => None,
        };
        Ok(json!({
            "packs": blobs_api.pack_stats(),
            "packed_unreferenced": unreferenced,
            "unreferenced_bytes": unreferenced_bytes,
            "repack": prepared.map(|p| p.report),
            "pack_check": pack_check,
            "pack_problems": blobs_api.pack_problems(),
            "project": self.name,
            "dry_run": o.dry_run,
            "blobs_total": total,
            "tip_cache": {"files": cache_files, "bytes": cache_bytes},
            "blobs_kept": kept,
            "blobs_removed": removed,
            "bytes_removed": bytes,
            "receipts_removed": receipts_removed,
            "folders_removed": folders_removed,
            "search_indexes_removed": search_indexes_removed,
            "roots": marks.roots.len(),
            "holds": holds,
            "blocked_ms": blocked.as_millis() as u64,
            "ms": started.elapsed().as_millis() as u64,
        }))
    }

    /// Adds to each problem the path the tip has that content at.
    fn name_damaged(&self, problems: &mut [String]) -> Result<()> {
        if problems.is_empty() {
            return Ok(());
        }
        let (_, tip) = self.store.tip_manifest_shared()?;
        for problem in problems {
            let found = tip
                .entries
                .iter()
                .find(|(_, e)| problem.contains(&e.hash.to_hex()));
            if let Some((path, _)) = found {
                problem.push_str(&format!(" ({})", path.as_str()));
            }
        }
        Ok(())
    }

    /// The `.batch` and `.verify` folders nobody has used for `age`, with their cards.
    fn stale_folder_cards(&self, age: Duration) -> Vec<(&'static str, PathBuf)> {
        [BATCH_ID, VERIFY_ID]
            .into_iter()
            .map(|id| (id, self.cards_dir().join(format!("{id}.json"))))
            .filter(|(_, card)| card.is_file() && older_than(card, age))
            .collect()
    }

    /// Leave to remove files of the project, until dropped: refused once it is being deleted, for
    /// its paths can then be another project's.
    fn removing(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        let removing = lock(&self.family.removing);
        if self.is_retired() {
            return Err(JigError::not_found(
                tr!(es: "se está borrando {}: su limpieza se deja aquí", en: "{} is being deleted: its cleanup stops here", self.family.name),
            ));
        }
        Ok(removing)
    }

    /// Closes the gates of this project and of its other trunks, trying for up to `wait`. Each attempt
    /// is short, so that a gate that cannot close yet does not keep newcomers waiting; attempts grow
    /// so that a busy project is still collected. No other project is touched.
    fn close_gates<'a>(
        &'a self,
        siblings: &'a [std::sync::Arc<Project>],
        wait: Duration,
    ) -> Option<Vec<crate::gate::Closed<'a>>> {
        let deadline = Instant::now() + wait;
        let mut attempt = Duration::from_millis(25);
        // For the whole loop: copies wait, or overlapping ones would never leave the gate empty.
        let _pending: Vec<_> = std::iter::once(&self.ext.gate)
            .chain(siblings.iter().map(|s| &s.ext.gate))
            .map(|gate| gate.collector_pending())
            .collect();
        loop {
            let until = Instant::now() + attempt;
            let gates = std::iter::once(&self.ext.gate)
                .chain(siblings.iter().map(|s| &s.ext.gate))
                .map_while(|gate| {
                    gate.close_within(until.saturating_duration_since(Instant::now()))
                })
                .collect::<Vec<_>>();
            if gates.len() == siblings.len() + 1 {
                return Some(gates);
            }
            drop(gates);
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
            attempt = (attempt * 2).min(MAX_ATTEMPT);
        }
    }
}

/// Where a collection is, for the tests that watch what it does with the gate.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Stage {
    /// The new pack is written; the gate has not been closed yet.
    Packed,
    /// The gate has just been closed.
    Closed,
    /// The work of this closing is done; the gate opens next.
    Opening,
    /// The gate is open again.
    Opened,
    /// A few of the copies the new pack made redundant are gone; the gate is open.
    Removed,
}

#[cfg(test)]
pub(crate) type Probe = Box<dyn FnMut(Stage)>;

#[cfg(test)]
thread_local! {
    /// Called by the collections this thread runs.
    pub(crate) static PROBE: std::cell::RefCell<Option<Probe>> = const { std::cell::RefCell::new(None) };
}

fn probe(_stage: Stage) {
    #[cfg(test)]
    PROBE.with(|p| {
        if let Some(f) = p.borrow_mut().as_mut() {
            f(_stage);
        }
    });
}

/// When the verifier's current round began, if one is in progress.
fn lock_running_since(p: &Project) -> Option<u64> {
    crate::util::lock(&p.ext.verify.running)
        .as_ref()
        .map(|r| r.since_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_words_finds_only_whole_64_digit_words() {
        let a = "ab".repeat(32);
        let long = "cd".repeat(33);
        let short = "ef".repeat(31);
        let text = format!(r#"{{"x":"{a}","y":"{long}","z":"{short}","w":"{a}f"}}"#);
        let found = hex_words(text.as_bytes());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].to_hex(), a);
    }

    fn tree(store: &jig_store::Store, files: usize) -> Manifest {
        let mut m = Manifest::new();
        for i in 0..files {
            let text = format!("f{i}");
            m.entries.insert(
                jig_types::RelPath::new(&text).unwrap(),
                jig_types::Entry {
                    mode: None,
                    kind: jig_types::EntryKind::File { executable: false },
                    hash: store.put_bytes(text.as_bytes()).unwrap(),
                    size: text.len() as u64,
                },
            );
        }
        m
    }

    /// A project whose only history is `photos` photos of a folder, each with one file changed.
    fn with_photos(
        files: usize,
        photos: usize,
    ) -> (tempfile::TempDir, tempfile::TempDir, Project, Vec<Hash>) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        let base = tree(&project.store, files);
        let manifests: Vec<Hash> = (0..photos)
            .map(|v| {
                let mut m = base.clone();
                let text = format!("v{v}");
                let entry = m
                    .entries
                    .get_mut(&jig_types::RelPath::new("f0").unwrap())
                    .unwrap();
                entry.hash = project.store.put_bytes(text.as_bytes()).unwrap();
                entry.size = text.len() as u64;
                project.store.put_manifest(&m).unwrap()
            })
            .collect();
        project.store.sync_blobs().unwrap();
        let names: String = manifests
            .iter()
            .map(|h| format!("{}\n", h.to_hex()))
            .collect();
        std::fs::write(project.cards_dir().join("p-01.held"), names).unwrap();
        (home, work, project, manifests)
    }

    #[test]
    fn a_later_collection_reads_only_the_manifests_it_has_not_seen_and_none_inside_the_gate() {
        let (_h, _w, project, manifests) = with_photos(20, 30);
        let read = || lock(&project.family.collecting).read;
        let options = GcOptions {
            grace: Duration::ZERO,
            ..GcOptions::default()
        };
        let first = project.gc(&options).unwrap();
        assert_eq!(read(), 30);
        let second = project.gc(&options).unwrap();
        assert_eq!(read(), 30, "nothing new to read");
        assert_eq!(first["roots"], second["roots"]);
        assert_eq!(second["blobs_removed"], 0, "{second}");
        for hash in &manifests {
            assert!(project.store.blobs().size_of(hash).is_some());
        }
        // A photo that goes away takes what only it named.
        let kept: String = manifests[1..]
            .iter()
            .map(|h| format!("{}\n", h.to_hex()))
            .collect();
        std::fs::write(project.cards_dir().join("p-01.held"), kept).unwrap();
        let third = project.gc(&options).unwrap();
        assert_eq!(
            third["blobs_removed"], 2,
            "its manifest and its version of f0: {third}"
        );
    }

    /// The answer of a `land` outlives what it named: it is still there to answer a send that
    /// comes again, and holds no contents.
    #[test]
    fn an_old_answer_of_a_land_holds_no_contents() {
        let (_h, _w, project, manifests) = with_photos(3, 2);
        std::fs::write(project.cards_dir().join("p-01.held"), manifests[1].to_hex()).unwrap();
        let answer = crate::ledger::LedgerEntry {
            op: "land".into(),
            response: json!({"tx": 1}),
            check: Some(json!({"photo": manifests[0].to_hex()})),
        };
        crate::ledger::store(&project.home, "sent", &answer, false).unwrap();
        let options = GcOptions {
            grace: Duration::ZERO,
            ..GcOptions::default()
        };
        project.gc(&options).unwrap();
        assert!(project.store.blobs().size_of(&manifests[0]).is_some());
        let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        for shard in std::fs::read_dir(project.home.join("requests")).unwrap() {
            for file in std::fs::read_dir(shard.unwrap().path()).unwrap() {
                let file = std::fs::File::options()
                    .write(true)
                    .open(file.unwrap().path())
                    .unwrap();
                file.set_modified(eight_days_ago).unwrap();
            }
        }
        project.gc(&options).unwrap();
        assert!(project.store.blobs().size_of(&manifests[0]).is_none());
        assert!(project.store.blobs().size_of(&manifests[1]).is_some());
        let kept = crate::ledger::lookup(&project.home, "sent").unwrap();
        assert_eq!(kept.map(|e| e.response), Some(answer.response));
    }

    /// As if everything the store holds had been there for a day.
    fn age(project: &Project) {
        let day_ago = SystemTime::now() - Duration::from_secs(24 * 3600);
        for (_, path) in loose_blobs(&project.store.root_dir().join("blobs"), &|| {}).unwrap() {
            let file = std::fs::File::open(path).unwrap();
            file.set_modified(day_ago).unwrap();
        }
    }

    /// A tree nothing refers to, and `under` with one more file kept as its changes against it.
    fn put_over(store: &jig_store::Store, base: &Hash, under: &Manifest) -> Hash {
        let mut chain = store.manifest_chain(Some(base), under).unwrap();
        let mut over = under.clone();
        let path = jig_types::RelPath::new("over").unwrap();
        let entry = jig_types::Entry {
            mode: None,
            kind: jig_types::EntryKind::File { executable: false },
            hash: store.put_bytes(b"over").unwrap(),
            size: 4,
        };
        over.entries.insert(path.clone(), entry);
        let change = jig_types::Change {
            path,
            op: jig_types::ChangeOp::Add(entry),
        };
        store.put_in_chain(&mut chain, &over, &[change]).unwrap()
    }

    fn at(stage: impl Fn(Stage) -> bool + 'static, act: impl FnOnce() + 'static) {
        let mut act = Some(act);
        PROBE.with(|p| {
            *p.borrow_mut() = Some(Box::new(move |now| {
                if stage(now)
                    && let Some(act) = act.take()
                {
                    act();
                }
            }));
        });
    }

    fn held(project: &Project, over: &Hash, under: &Hash, when: &str) {
        let blobs = project.store.blobs();
        assert!(blobs.size_of(under).is_some(), "{when}: its base is gone");
        project.store.forget_manifest(over);
        assert!(project.store.read_manifest(over).is_ok(), "{when}");
    }

    /// Written after the look at every record, before or right at the closing that deletes.
    #[test]
    fn a_record_written_during_a_collection_keeps_the_manifest_under_it() {
        for when in ["packed", "closed"] {
            let (_h, _w, project, _) = with_photos(3, 2);
            let project = std::rc::Rc::new(project);
            let base = tree(&project.store, 5);
            let under = project.store.put_manifest(&base).unwrap();
            age(&project);
            let over = std::rc::Rc::new(std::cell::Cell::new(None));
            let (writer, tell) = (project.clone(), over.clone());
            at(
                move |now| match when {
                    "packed" => matches!(now, Stage::Packed),
                    _ => matches!(now, Stage::Closed),
                },
                move || tell.set(Some(put_over(&writer.store, &under, &base))),
            );
            let done = project.gc(&GcOptions::default());
            PROBE.with(|p| p.borrow_mut().take());
            done.unwrap();
            held(&project, &over.get().unwrap(), &under, when);
        }
    }

    /// The first look asks for every record. One that cannot be read then is asked again.
    #[cfg(unix)]
    #[test]
    fn a_record_that_could_not_be_read_at_first_still_keeps_the_manifest_under_it() {
        use std::os::unix::fs::PermissionsExt;
        let (_h, _w, project, _) = with_photos(3, 2);
        let base = tree(&project.store, 5);
        let under = project.store.put_manifest(&base).unwrap();
        age(&project);
        let over = put_over(&project.store, &under, &base);
        project.store.sync_blobs().unwrap();
        let blobs = project.store.root_dir().join("blobs");
        let (_, file) = (loose_blobs(&blobs, &|| {}).unwrap().into_iter())
            .find(|(hash, _)| *hash == over)
            .unwrap();
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&file, mode(0)).unwrap();
        if std::fs::read(&file).is_ok() {
            return; // Nothing is unreadable for root.
        }
        at(
            |now| matches!(now, Stage::Closed),
            move || std::fs::set_permissions(&file, mode(0o444)).unwrap(),
        );
        let done = project.gc(&GcOptions::default());
        PROBE.with(|p| p.borrow_mut().take());
        done.unwrap();
        held(&project, &over, &under, "unreadable at first");
    }

    /// Cut between two closings: what is left opens, and the next collection, whose barrier knows
    /// nothing of what the one that was cut saw, keeps the same.
    #[test]
    fn a_collection_cut_halfway_loses_nothing_and_neither_does_the_next() {
        let (home, work, project, photos) = with_photos(3, 4);
        let project = std::rc::Rc::new(project);
        for i in 0..CHUNK * 2 {
            let junk = format!("junk {i}");
            project.store.put_bytes(junk.as_bytes()).unwrap();
        }
        let base = tree(&project.store, 5);
        let under = project.store.put_manifest(&base).unwrap();
        age(&project);
        let over = std::rc::Rc::new(std::cell::Cell::new(None));
        let (writer, tell) = (project.clone(), over.clone());
        let mut closings = 0;
        PROBE.with(|p| {
            *p.borrow_mut() = Some(Box::new(move |now| match now {
                Stage::Closed if closings == 0 => {
                    tell.set(Some(put_over(&writer.store, &under, &base)));
                    writer.store.sync_blobs().unwrap();
                    closings = 1;
                }
                Stage::Opened => std::panic::panic_any("cut"),
                _ => {}
            }));
        });
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            project.gc(&GcOptions::default())
        }));
        PROBE.with(|p| p.borrow_mut().take());
        assert!(cut.is_err());
        drop(project);

        let store = jig_store::Store::open(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        let over = over.get().unwrap();
        held(&project, &over, &under, "after the cut");
        let done = project.gc(&GcOptions::default()).unwrap();
        assert!(done["blobs_removed"].as_u64().unwrap() > 0, "{done}");
        held(&project, &over, &under, "after the next one");
        for photo in &photos {
            project.store.forget_manifest(photo);
            assert!(project.store.read_manifest(photo).is_ok());
        }
    }

    /// The new pack is damaged before it is put in use: it is refused and no loose copy goes.
    #[cfg(unix)]
    #[test]
    fn a_new_pack_that_does_not_load_removes_nothing() {
        let (_h, _w, project, photos) = with_photos(40, 3);
        age(&project);
        let packs = project.store.root_dir().join("blobs/packs");
        at(
            |now| matches!(now, Stage::Packed),
            move || {
                for file in std::fs::read_dir(packs).unwrap().flatten() {
                    if file.path().extension().is_some_and(|e| e == "pack") {
                        let len = file.metadata().unwrap().len();
                        let mut open = std::fs::OpenOptions::new();
                        std::fs::set_permissions(
                            file.path(),
                            std::os::unix::fs::PermissionsExt::from_mode(0o644),
                        )
                        .unwrap();
                        let cut = open.write(true).open(file.path()).unwrap();
                        cut.set_len(len / 2).unwrap();
                    }
                }
            },
        );
        let options = GcOptions {
            repack: true,
            ..GcOptions::default()
        };
        let ended = project.gc(&options);
        PROBE.with(|p| p.borrow_mut().take());
        assert!(ended.is_err(), "{ended:?}");
        for photo in &photos {
            project.store.forget_manifest(photo);
            let tree = project.store.read_manifest(photo).unwrap();
            for entry in tree.entries.values() {
                assert!(project.store.read(&entry.hash).is_ok());
            }
        }
    }

    /// `JIG_PHOTOS=2000 cargo test -p jig-server --lib gc_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn gc_cost_with_history() {
        let many: usize = std::env::var("JIG_PHOTOS").map_or(2000, |n| n.parse().unwrap());
        let (_h, _w, project, _) = with_photos(2000, many);
        for run in ["first", "second", "third"] {
            let out = project.gc(&GcOptions::default()).unwrap();
            println!(
                "gc {run}: median ms {} blocked_ms {}",
                out["ms"], out["blocked_ms"]
            );
        }
    }
}

#[cfg(test)]
mod scale_tests;

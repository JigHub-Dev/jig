//! `gc`: space collection for one project (contract F4 §9.1), asked for by hand (`jig gc`) or by the
//! server itself (`autogc`): one path for both. Safe against crashes and against operations in
//! progress, conservative about what counts as referenced.
//!
//! The slow work (marking, writing and checking a pack) runs while the project keeps working, under a
//! write barrier of the store. The project's gate is closed only to swap the pack in and to delete, a
//! few hundred files at a time, after marking again what changed meanwhile. Only the gates of this
//! project (and its trunks) are ever closed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{Hash, Manifest};
use serde_json::{Value, json};

use crate::batch::BATCH_ID;
use crate::card::{FolderCard, FolderState};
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
    /// Read every blob of every pack back and check it against its hash.
    pub verify_packs: bool,
    /// The most bytes of loose blobs one repack packs; the rest wait for the next one.
    pub batch_bytes: Option<u64>,
    /// Merge the old packs into the new one. Without it only the new blobs are written, so the
    /// temporary space is the size of one batch.
    pub merge: bool,
    /// Memory for reconstructed contents while packing.
    pub cache_bytes: usize,
}

/// Files deleted per closing of the gate.
const CHUNK: usize = 500;
/// The longest one attempt to close the gate keeps newcomers waiting before it lets them pass again.
const MAX_ATTEMPT: Duration = Duration::from_millis(400);
/// Where what a collection learned is kept (project directory), for `usage` and `autogc`.
pub(crate) const STATE_FILE: &str = "gc-state.json";

/// What the last collection left behind.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct GcState {
    pub last_unix_ms: u64,
    /// Stored bytes of packed contents nothing referred to, which the next merge drops.
    pub unreferenced_bytes: u64,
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

/// What is referenced, built in one full pass and then topped up with what changed.
#[derive(Default)]
struct Marks {
    roots: HashSet<Hash>,
    /// The previous version of each content at the same path (and of each manifest): the bases a
    /// repack prefers for its deltas.
    hints: HashMap<Hash, Hash>,
    /// The tip of the first trunk already read.
    tip: u64,
    /// Records already read of each other trunk.
    extra: HashMap<String, usize>,
    /// Roots whose manifest was already looked into.
    expanded: HashSet<Hash>,
    /// When the last pass began.
    since: Option<SystemTime>,
}

/// Whether the file changed (content, or its place: a rename changes the ctime) since `since`.
fn changed_since(path: &Path, since: SystemTime) -> bool {
    use std::os::unix::fs::MetadataExt;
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
            verify_packs: false,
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

/// Files bigger than this are not searched for references (none of ours is).
const MAX_STATE_FILE: u64 = 256 * 1024 * 1024;

impl Project {
    /// The content a manifest blob lists, when `hash` names one.
    fn manifest_blob(&self, hash: &Hash) -> Option<Manifest> {
        let len = self.store.blobs().size_of(hash)?;
        if len > 256 * 1024 * 1024 {
            return None;
        }
        let prefix = self.store.blobs().read_range(hash, 0, 11).ok()?;
        if prefix != b"{\"entries\":" {
            return None;
        }
        let bytes = self.store.read(hash).ok()?;
        if !bytes.starts_with(b"{\"entries\":") {
            return None;
        }
        Manifest::from_bytes(&bytes).ok()
    }

    /// Adds to `marks` what is referenced: everything the first time, then what changed since.
    fn mark(&self, marks: &mut Marks) -> Result<()> {
        let began = SystemTime::now();
        let since = marks.since.replace(began);
        let mut roots: Vec<Hash> = Vec::new();

        // Every trunk of the project counts: a content only a closed trunk refers to is still referenced.
        let tip = self.store.tip();
        let mut logs: Vec<Vec<jig_types::TxRecord>> = Vec::new();
        if tip.0 > marks.tip {
            logs.push(self.store.records(marks.tip + 1..=tip.0)?);
            marks.tip = tip.0;
        }
        for (name, records) in self.store.extra_trunk_records()? {
            let read = marks.extra.entry(name).or_insert(0);
            let new: Vec<_> = records.into_iter().skip(*read).collect();
            *read += new.len();
            logs.push(new);
        }
        for records in logs {
            let mut previous_manifest: Option<Hash> = None;
            for record in records {
                roots.push(record.manifest);
                if let Some(prev) = previous_manifest.replace(record.manifest)
                    && prev != record.manifest
                {
                    marks.hints.insert(record.manifest, prev);
                }
                if let Some(notes) = record.dossier.notes {
                    roots.push(notes);
                }
                for change in &record.changes {
                    match &change.op {
                        jig_types::ChangeOp::Add(e) | jig_types::ChangeOp::Delete(e) => {
                            roots.push(e.hash);
                        }
                        jig_types::ChangeOp::Modify { from, to } => {
                            roots.push(from.hash);
                            roots.push(to.hash);
                            if from.hash != to.hash {
                                marks.hints.insert(to.hash, from.hash);
                            }
                        }
                    }
                }
            }
        }
        // Everything the project keeps besides the contents and the log can name a content: the cards,
        // the stat caches, the verifier's state, the approvals (a held change lives only by its photo
        // and base), the resolver's records and attempts, the settings. The scan is by directory, not
        // by a list that would have to grow with every feature (review RB1). The receipts are the
        // exception: the expired ones were deleted before the first pass.
        let store_dir = self.store.root_dir().to_path_buf();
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
        json_files(&receipts, &mut files);
        json_files(&self.home.join("requests"), &mut files);
        for file in &files {
            if since.is_some_and(|since| !changed_since(file, since)) {
                continue;
            }
            if std::fs::metadata(file).is_ok_and(|m| m.len() <= MAX_STATE_FILE)
                && let Ok(bytes) = std::fs::read(file)
            {
                roots.extend(hex_words(&bytes));
            }
        }
        for dir in std::fs::read_dir(&receipts).into_iter().flatten().flatten() {
            if let Some(name) = dir.file_name().to_str()
                && let Ok(hash) = Hash::from_hex(name)
            {
                roots.push(hash);
            }
        }
        marks
            .roots
            .extend(lock(&self.family.pins.0).keys().copied());
        for hash in roots {
            marks.roots.insert(hash);
            if marks.expanded.insert(hash)
                && let Some(manifest) = self.manifest_blob(&hash)
            {
                marks
                    .roots
                    .extend(manifest.entries.values().map(|e| e.hash));
            }
        }
        Ok(())
    }

    /// Removes, of `candidates`, the loose contents nothing refers to, without waiting for their
    /// grace time: what a refused operation stored.
    pub(crate) fn sweep(&self, candidates: &HashSet<Hash>) -> Result<()> {
        if candidates.is_empty() {
            return Ok(());
        }
        let wait = Duration::from_secs(10);
        let deadline = Instant::now() + wait;
        let _one = loop {
            match self.family.collecting.try_lock() {
                Ok(one) => break one,
                Err(TryLockError::Poisoned(one)) => break one.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(busy("hay una limpieza de este proyecto en marcha"));
                }
            }
        };
        let siblings = self.other_trunks();
        let Some(_closed) = self.close_gates(&siblings, wait) else {
            return Err(busy("hay operaciones en curso en el proyecto"));
        };
        jig_scan::bump_epoch();
        let mut marks = Marks::default();
        self.mark(&mut marks)?;
        let blobs = self.store.blobs();
        for hash in candidates.difference(&marks.roots) {
            let _ = std::fs::remove_file(blobs.get_path(hash));
        }
        blobs.forget_usage();
        Ok(())
    }

    /// The other trunks of this project (P1): they make references to the same contents.
    fn other_trunks(&self) -> Vec<std::sync::Arc<Project>> {
        self.family
            .names()
            .into_iter()
            .filter(|n| n != self.trunk())
            .filter_map(|n| self.family.get(&n))
            .collect()
    }

    /// On a project with a quota, a free folder keeps no photo of what a refused `land` left in it
    /// (reason `land` or `rebase`; its files are still there), nor a stat cache that names contents.
    fn forget_refused_photos(&self) -> Result<()> {
        if self.quota_bytes()?.is_none() {
            return Ok(());
        }
        for card in self.list_cards()? {
            if card.state != FolderState::Free || card.id == BATCH_ID || card.id == VERIFY_ID {
                continue;
            }
            self.with_folder(&card.id, |ctx| {
                if ctx.card.state != FolderState::Free {
                    return Ok(());
                }
                ctx.card
                    .photos
                    .retain(|p| p.reason != "land" && p.reason != "rebase");
                ctx.forget_scan();
                ctx.save()
            })?;
        }
        Ok(())
    }

    /// `gc(options)`: removes what nothing references.
    pub fn gc(&self, o: &GcOptions) -> Result<Value> {
        let started = Instant::now();
        // A collection that panicked must not keep the project from being collected again.
        let _one = match self.family.collecting.try_lock() {
            Ok(one) => one,
            Err(TryLockError::Poisoned(one)) => one.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(busy(
                    "ya hay una limpieza de este proyecto en marcha; vuelve a intentar jig gc en un momento",
                ));
            }
        };
        // The other trunks of the project make references to the same contents (P1): their gates close too.
        let siblings = self.other_trunks();
        if !o.dry_run {
            self.forget_refused_photos()?;
            for sibling in &siblings {
                sibling.forget_refused_photos()?;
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

        // 2. From here on the store records what is stored or found present, and every folder's
        // in-memory scan state (which vouches that unchanged contents are in the store) is forgotten.
        let blobs_api = self.store.blobs();
        blobs_api.start_barrier();
        let _barrier = Barrier(blobs_api);
        if !o.dry_run {
            jig_scan::bump_epoch();
        }
        let mut marks = Marks::default();
        self.mark(&mut marks)?;

        // 3. What nothing refers to. A verifier round in progress holds trees nobody else refers to
        // (the candidates of its search): what was written since it began is kept.
        let grace_now = || match lock_running_since(self) {
            Some(since_ms) => o.grace + Duration::from_millis(now_ms().saturating_sub(since_ms)),
            None => o.grace,
        };
        let grace = grace_now();
        let (mut total, mut kept) = (0u64, 0u64);
        let mut candidates: Vec<(Hash, PathBuf, u64)> = Vec::new();
        let blobs = self.store.root_dir().join("blobs");
        for shard in std::fs::read_dir(&blobs)?.flatten() {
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
                let Ok(hash) = Hash::from_hex(&format!("{prefix}{rest}")) else {
                    continue;
                };
                total += 1;
                if marks.roots.contains(&hash) || !older_than(&blob.path(), grace) {
                    kept += 1;
                    continue;
                }
                candidates.push((hash, blob.path(), blob.metadata().map_or(0, |m| m.len())));
            }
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
                hints: &marks.hints,
                dry_run: o.dry_run,
                max_loose_bytes: o.batch_bytes,
                keep_old_packs: !o.merge,
                cache_bytes: o.cache_bytes,
            })?);
        }
        probe(Stage::Packed);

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
                        "hay operaciones en curso en el proyecto; vuelve a intentar jig gc en un momento",
                    ));
                };
                let held = Instant::now();
                probe(Stage::Closed);
                jig_scan::bump_epoch();
                self.mark(&mut marks)?;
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
                let end = candidates.len().min(next + CHUNK);
                for (hash, path, size) in &candidates[next..end] {
                    if wanted(hash) || !older_than(path, grace) {
                        kept += 1;
                        continue;
                    }
                    if std::fs::remove_file(path).is_ok() {
                        removed += 1;
                        bytes += size;
                    }
                }
                next = end;
                let mut done = next == candidates.len();
                if done && let Some(p) = prepared.as_mut() {
                    done = blobs_api.repack_remove(p, CHUNK)?;
                }
                probe(Stage::Opening);
                drop(closed);
                holds += 1;
                blocked = blocked.max(held.elapsed());
                probe(Stage::Opened);
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            blobs_api.forget_usage();
        }
        for dir in trash {
            let _ = std::fs::remove_dir_all(dir);
        }

        let unreferenced: Vec<u64> = blobs_api
            .packed_stored()
            .into_iter()
            .filter(|(h, _)| !marks.roots.contains(h))
            .map(|(_, stored)| stored)
            .collect();
        let unreferenced_bytes: u64 = unreferenced.iter().sum();
        if !o.dry_run {
            GcState {
                last_unix_ms: now_ms(),
                unreferenced_bytes,
            }
            .write(self.store.root_dir())?;
            self.apply_quota();
        }
        let pack_check = o.verify_packs.then(|| blobs_api.verify_packs());
        Ok(json!({
            "packs": blobs_api.pack_stats(),
            "packed_unreferenced": unreferenced.len(),
            "unreferenced_bytes": unreferenced_bytes,
            "repack": prepared.map(|p| p.report),
            "pack_check": pack_check,
            "pack_problems": blobs_api.pack_problems(),
            "project": self.name,
            "dry_run": o.dry_run,
            "blobs_total": total,
            "blobs_kept": kept,
            "blobs_removed": removed,
            "bytes_removed": bytes,
            "receipts_removed": receipts_removed,
            "folders_removed": folders_removed,
            "roots": marks.roots.len(),
            "holds": holds,
            "blocked_ms": blocked.as_millis() as u64,
            "ms": started.elapsed().as_millis() as u64,
        }))
    }

    /// The `.batch` and `.verify` folders nobody has used for `age`, with their cards.
    fn stale_folder_cards(&self, age: Duration) -> Vec<(&'static str, PathBuf)> {
        [BATCH_ID, VERIFY_ID]
            .into_iter()
            .map(|id| (id, self.cards_dir().join(format!("{id}.json"))))
            .filter(|(_, card)| card.is_file() && older_than(card, age))
            .collect()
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
}

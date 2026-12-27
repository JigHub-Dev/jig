//! Copying the history of a project into a new one (P6).
//!
//! [`Store::copy_history_into`] fills a staged project (see [`Store::stage`]) with the records of
//! `@1..=cut` and exactly the contents they need, sharing the bytes with the source as the mode says.
//! It touches nothing of the source and publishes nothing: the caller writes `origin.json`, makes
//! the project appear with [`Store::publish`], and a crash before that leaves only a staging
//! directory that [`crate::clean_staging`] removes.
//!
//! Why a copy never depends on the original afterwards: loose blobs are immutable files that nothing
//! rewrites in place (they are made `0444` and only ever renamed in or unlinked), so a clone or a
//! hard link of one stays valid when the other project collects garbage or repacks; the filesystem
//! counts the references. A pack is shared whole only when the copy takes everything the source has
//! (the cut is the tip and the notes come too); packs are self-contained (a repack merges them), so
//! the shared pack needs nothing the copy lacks. Otherwise the contents the cut needs are written
//! one by one as loose blobs, so nothing past the cut and no withheld notes travel inside a pack.
//! The trunk log is never shared: it is written record by record.

// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::tr;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jig_types::{Entry, EntryKind, Hash, JigError, Manifest, NotesRedacted, RelPath, TxId};
use serde::{Deserialize, Serialize};

use crate::Store;
use crate::origin::ShareMode;
use crate::pack::PackSet;

type Result<T> = std::result::Result<T, JigError>;

/// What to copy and how to hold it.
#[derive(Debug, Clone, Copy)]
pub struct CopyOptions {
    /// The last `@N` to copy; `None` is the tip.
    pub until: Option<u64>,
    /// Copy the long notes. Without them each record keeps their hash and size as `notes_redacted`.
    pub notes: bool,
    /// How the contents are held.
    pub share: ShareMode,
}

/// What a copy did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CopyReport {
    /// The last `@N` copied.
    pub tip: u64,
    /// Hash of the manifest at `tip`.
    pub tip_manifest: String,
    /// Records written.
    pub records: u64,
    /// Contents written as loose blobs (shared or copied).
    pub blobs: u64,
    /// Blobs whose blocks are shared with the source (clone or hard link).
    pub blobs_shared: u64,
    /// Blobs written as new bytes.
    pub blobs_copied: u64,
    /// Pack files shared whole.
    pub packs_shared: u64,
    /// Packed contents rebuilt as loose blobs (a cut or withheld notes keep the pack out).
    pub packed_rebuilt: u64,
    /// Bytes written as new data (not shared).
    pub bytes_copied: u64,
    /// Records whose notes were withheld.
    pub notes_withheld: u64,
}

#[derive(Default)]
struct Durable {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Durable {
    fn dir(&mut self, path: &Path) -> io::Result<()> {
        if !path.exists() {
            fs::create_dir_all(path)?;
            self.dirs.push(path.to_path_buf());
            if let Some(parent) = path.parent() {
                self.dirs.push(parent.to_path_buf());
            }
        }
        Ok(())
    }

    fn flush(&self, root: &Path) -> Result<()> {
        for file in &self.files {
            jig_fs::fsync_submit(&File::open(file)?)?;
        }
        for dir in &self.dirs {
            jig_fs::fsync_submit(&File::open(dir)?)?;
        }
        jig_fs::full_fsync_path(root)?;
        Ok(())
    }
}

/// Puts `from` at `to` the way `share` says; returns `(shared, bytes written)`.
fn put(from: &Path, to: &Path, share: ShareMode, sync: &mut Durable) -> Result<(bool, u64)> {
    if let Some(parent) = to.parent() {
        sync.dir(parent)?;
    }
    match share {
        ShareMode::Link => match fs::hard_link(from, to) {
            Ok(()) => return Ok((true, 0)),
            // Another volume, or one that cannot link: the copy still holds.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok((true, 0)),
            Err(_) => {}
        },
        ShareMode::None => {
            let bytes = plain_copy(from, to)?;
            sync.files.push(to.to_path_buf());
            return Ok((false, bytes));
        }
        ShareMode::Clone => {}
    }
    let cloned = jig_fs::clone_or_copy_file(from, to)?;
    if cloned {
        Ok((true, 0))
    } else {
        sync.files.push(to.to_path_buf());
        Ok((false, fs::metadata(to).map_or(0, |m| m.len())))
    }
}

/// Copies the bytes of `from` into a new file `to`, never by cloning.
fn plain_copy(from: &Path, to: &Path) -> Result<u64> {
    let mut input = File::open(from)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(to)?;
    Ok(io::copy(&mut input, &mut out)?)
}

/// The most links a [`Trees`] can step back to follow a manifest that hangs from an earlier one.
const UNDO_STEPS: usize = 256;

/// What [`Trees::visit`] found the manifest kept as.
pub(crate) enum Seen {
    /// Records, with the length of its canonical JSON.
    Record,
    /// Its whole JSON, of this length.
    Whole(u64),
}

/// A link applied to the tree of a [`Trees`]: what it was before, and the paths it touched.
struct Step {
    from: Option<Hash>,
    before: Vec<(RelPath, Option<Entry>)>,
}

/// Walks the manifests of a history and hands over the entries of their trees without building each
/// one: a single tree follows the chains of records, and only what changed since the last manifest
/// handed over is looked at. Every entry of every tree visited is handed over at least once, and
/// nothing that is in none of them.
///
/// With `verify`, the canonical JSON of each link is put together from the piece of each entry and
/// hashed, which checks what rebuilding the tree checks. It holds one tree and the last
/// [`UNDO_STEPS`] changes, for as long as the walk lasts.
pub(crate) struct Trees<R, W> {
    /// The record of a manifest; `None` when it is kept whole.
    record: R,
    /// The verified bytes of a manifest kept whole.
    whole: W,
    verify: bool,
    at: Option<Hash>,
    entries: BTreeMap<RelPath, Entry>,
    pieces: BTreeMap<RelPath, Box<[u8]>>,
    json: Vec<u8>,
    undo: Vec<Step>,
    all_dirty: bool,
    dirty: BTreeSet<RelPath>,
    /// Paths of whole manifests already found to be valid.
    paths: HashSet<Box<str>>,
}

fn piece(path: &RelPath, entry: &Entry) -> Result<Box<[u8]>> {
    let mut out = serde_json::to_vec(path)?;
    out.push(b':');
    serde_json::to_writer(&mut out, entry)?;
    Ok(out.into_boxed_slice())
}

impl<R, W> Trees<R, W>
where
    R: Fn(&Hash) -> Result<Option<Vec<u8>>>,
    W: Fn(&Hash) -> Result<Vec<u8>>,
{
    pub(crate) fn new(record: R, whole: W, verify: bool) -> Self {
        Trees {
            record,
            whole,
            verify,
            at: None,
            entries: BTreeMap::new(),
            pieces: BTreeMap::new(),
            json: Vec::new(),
            undo: Vec::new(),
            all_dirty: true,
            dirty: BTreeSet::new(),
            paths: HashSet::new(),
        }
    }

    /// Hands to `entry`, in path order, those of the tree of `hash` that were not handed over
    /// before (and possibly some that were), directories left out. `proven` is told of each record
    /// found to rebuild what its name says, with the length of its JSON. After an error nothing was
    /// handed over: the caller reads the manifest the long way, which says what is wrong.
    pub(crate) fn visit(
        &mut self,
        hash: &Hash,
        proven: &mut impl FnMut(Hash, u64),
        entry: &mut impl FnMut(&str, &Entry),
    ) -> Result<Seen> {
        let Some(top) = (self.record)(hash)? else {
            let bytes = (self.whole)(hash)?;
            for (path, e) in whole_entries(&bytes, &mut self.paths)? {
                if e.kind != EntryKind::Dir {
                    entry(&path, &e);
                }
            }
            return Ok(Seen::Whole(bytes.len() as u64));
        };
        if let Err(e) = self.walk_to(*hash, top, proven) {
            self.forget();
            return Err(e);
        }
        if std::mem::take(&mut self.all_dirty) {
            for (path, e) in &self.entries {
                if e.kind != EntryKind::Dir {
                    entry(path.as_str(), e);
                }
            }
        } else {
            for path in &self.dirty {
                if let Some(e) = self.entries.get(path)
                    && e.kind != EntryKind::Dir
                {
                    entry(path.as_str(), e);
                }
            }
        }
        self.dirty.clear();
        Ok(Seen::Record)
    }

    fn forget(&mut self) {
        self.at = None;
        self.entries.clear();
        self.pieces.clear();
        self.undo.clear();
        self.dirty.clear();
        self.all_dirty = true;
    }

    fn walk_to(
        &mut self,
        hash: Hash,
        top: Vec<u8>,
        proven: &mut impl FnMut(Hash, u64),
    ) -> Result<()> {
        // Down until the tree held, or one it came through, or the bottom of the chain.
        let mut chain = Vec::new();
        let mut next = (self.at != Some(hash)).then(|| (hash, top.clone()));
        let mut held = self.at == Some(hash);
        let mut whole = None;
        while let Some((name, record)) = next.take() {
            if chain.len() > usize::from(u8::MAX) {
                return Err(JigError::corrupt(format!(
                    "manifest {hash}: chain of records too long"
                )));
            }
            let base = crate::mlist::header(&record)?.base;
            chain.push((name, record));
            let Some(base) = base else { break };
            if self.at == Some(base) || self.undo.iter().any(|s| s.from == Some(base)) {
                self.rewind(&base)?;
                held = true;
            } else if let Some(record) = (self.record)(&base)? {
                next = Some((base, record));
            } else {
                whole = Some(base);
            }
        }
        if !held {
            self.forget();
            if let Some(base) = whole {
                self.entries = Manifest::from_bytes(&(self.whole)(&base)?)?.entries;
                if self.verify {
                    for (path, e) in &self.entries {
                        self.pieces.insert(path.clone(), piece(path, e)?);
                    }
                }
                self.at = Some(base);
            }
        }
        for (name, record) in chain.into_iter().rev() {
            let mut before = Vec::new();
            for (path, e) in crate::mlist::changes(&record)? {
                let old = match e {
                    Some(e) => {
                        if self.verify {
                            self.pieces.insert(path.clone(), piece(&path, &e)?);
                        }
                        self.entries.insert(path.clone(), e)
                    }
                    None => {
                        self.pieces.remove(&path);
                        self.entries.remove(&path)
                    }
                };
                if !self.all_dirty {
                    self.dirty.insert(path.clone());
                }
                before.push((path, old));
            }
            if self.undo.len() >= UNDO_STEPS {
                self.undo.drain(..UNDO_STEPS / 2);
            }
            let from = self.at;
            self.undo.push(Step { from, before });
            self.at = Some(name);
            // The links under the one asked for that the walk passes anyway are proven on the way;
            // one that does not check is left to whoever reads it. Not those of a chain read from
            // its bottom: most were proven by whoever proved what is under them.
            if self.verify && held && name != hash {
                let size = crate::mlist::header(&record)?.size;
                if self.named(&name, size) {
                    proven(name, size);
                }
            }
        }
        if self.verify {
            let size = crate::mlist::header(&top)?.size;
            if !self.named(&hash, size) {
                return Err(JigError::corrupt(format!(
                    "manifest {hash} does not match its hash (rebuilt from its records)"
                )));
            }
            proven(hash, size);
        }
        Ok(())
    }

    /// Takes back links until the tree held is that of `to`.
    fn rewind(&mut self, to: &Hash) -> Result<()> {
        while self.at != Some(*to) {
            let Some(step) = self.undo.pop() else {
                return Err(JigError::internal("a tree to go back to is not held"));
            };
            for (path, old) in step.before.into_iter().rev() {
                match old {
                    Some(e) => {
                        if self.verify {
                            self.pieces.insert(path.clone(), piece(&path, &e)?);
                        }
                        self.entries.insert(path.clone(), e);
                    }
                    None => {
                        self.pieces.remove(&path);
                        self.entries.remove(&path);
                    }
                }
                if !self.all_dirty {
                    self.dirty.insert(path);
                }
            }
            self.at = step.from;
        }
        Ok(())
    }

    /// Whether the tree held is the manifest `hash`, `size` bytes of canonical JSON.
    fn named(&mut self, hash: &Hash, size: u64) -> bool {
        self.json.clear();
        self.json.extend_from_slice(b"{\"entries\":{");
        for (i, piece) in self.pieces.values().enumerate() {
            if i > 0 {
                self.json.push(b',');
            }
            self.json.extend_from_slice(piece);
        }
        self.json.extend_from_slice(b"}}");
        self.json.len() as u64 == size && Hash::of(&self.json) == *hash
    }
}

/// A key of a JSON object, borrowed when it has nothing escaped.
#[derive(Deserialize)]
struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
struct WholeTree<'a> {
    #[serde(borrow)]
    entries: Pairs<'a>,
}

struct Pairs<'a>(Vec<(Cow<'a, str>, Entry)>);

impl<'de: 'a, 'a> Deserialize<'de> for Pairs<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Visit<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Visit<'a> {
            type Value = Pairs<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the entries of a manifest")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                let mut out = Vec::new();
                while let Some((Key(path), entry)) = map.next_entry::<Key<'a>, Entry>()? {
                    out.push((path, entry));
                }
                Ok(Pairs(out))
            }
        }
        d.deserialize_map(Visit(std::marker::PhantomData))
    }
}

/// The entries of a whole manifest as its JSON lists them, its paths checked as
/// [`Manifest::from_bytes`] does, each distinct one once.
fn whole_entries<'a>(
    bytes: &'a [u8],
    valid: &mut HashSet<Box<str>>,
) -> Result<Vec<(Cow<'a, str>, Entry)>> {
    let bad = |m: String| JigError::corrupt(format!("invalid manifest: {m}"));
    let tree: WholeTree<'a> = serde_json::from_slice(bytes).map_err(|e| bad(e.to_string()))?;
    for (path, _) in &tree.entries.0 {
        if !valid.contains(path.as_ref()) {
            RelPath::new(path).map_err(|e| bad(e.message))?;
            valid.insert(path.as_ref().into());
        }
    }
    Ok(tree.entries.0)
}

#[cfg(test)]
thread_local! {
    /// Takes, on this thread, the way that opens every tree, to compare with.
    pub(crate) static LONG_WAY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether to open every tree instead of walking the changes; only tests do.
pub(crate) fn long_way() -> bool {
    #[cfg(test)]
    return LONG_WAY.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

impl crate::BlobStore {
    /// Looks the packs up again, after files were added to `blobs/packs/` by something other than a repack.
    pub(crate) fn reload_packs(&self) {
        let set = PackSet::load(&self.packs_dir(), None);
        *self.packs.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(set);
    }

    /// `(pack, index)` of every pack that is loaded.
    fn pack_files(&self) -> Vec<(PathBuf, PathBuf)> {
        self.packs_snapshot()
            .packs
            .iter()
            .map(|p| (p.path.clone(), p.path.with_extension("idx")))
            .collect()
    }
}

impl Store {
    /// Copies `@1..=cut` of this project into `dest`, a staged project with no records.
    ///
    /// The records are written as they are, so ids, parents, manifests, hashes and the rest of every
    /// card are the same; with `notes: false` a record that has notes keeps only their hash and size.
    /// `dest` is made durable before this returns, but it is not published.
    pub fn copy_history_into(&self, dest: &Store, o: &CopyOptions) -> Result<CopyReport> {
        if dest.tip().0 != 0 {
            return Err(JigError::internal(
                "the destination of a copy must be empty",
            ));
        }
        let tip = self.tip().0;
        let cut = o.until.unwrap_or(tip);
        if tip == 0 {
            return Err(JigError::invalid(
                tr!(es: "el proyecto no tiene cambios que copiar", en: "the project has no changes to copy"),
            ));
        }
        if cut == 0 || cut > tip {
            return Err(JigError::not_found(
                tr!(es: "@{cut} no existe: el tronco llega a @{tip}", en: "@{cut} does not exist: the trunk reaches @{tip}"
                ),
            ));
        }
        let records = self.records(1..=cut)?;

        // What the cut needs: every manifest, every content in them, and the notes if they travel.
        let mut needed: Vec<Hash> = Vec::new();
        let mut seen: HashSet<Hash> = HashSet::new();
        fn want(needed: &mut Vec<Hash>, seen: &mut HashSet<Hash>, h: Hash) {
            if seen.insert(h) {
                needed.push(h);
            }
        }
        let mut report = CopyReport {
            tip: cut,
            ..CopyReport::default()
        };
        for record in &records {
            if o.notes
                && let Some(notes) = record.dossier.notes
            {
                want(&mut needed, &mut seen, notes);
            }
        }
        // With each, the manifests it is kept against, the bottom of its chain first: one of them
        // may be named by no record of this trunk.
        let mut named = HashSet::new();
        let mut manifests: Vec<Hash> = Vec::new();
        for record in &records {
            let mut chain = Vec::new();
            let mut next = Some(record.manifest);
            while let Some(hash) = next.filter(|h| named.insert(*h)) {
                chain.push(hash);
                next = self.blobs().manifest_base(&hash)?;
            }
            manifests.extend(chain.into_iter().rev());
        }
        let mut trees = Trees::new(
            |h: &Hash| self.blobs().manifest_record(h),
            |h: &Hash| self.blobs().read(h),
            // Each manifest a copied record names must hash to its name, as a rebuild would check: a
            // record with a sound CRC can still hold another tree.
            true,
        );
        let mut opened = HashSet::new();
        for manifest_hash in records.iter().map(|r| &r.manifest) {
            if !opened.insert(*manifest_hash) {
                continue;
            }
            let walked = !long_way()
                && trees
                    .visit(manifest_hash, &mut |_, _| {}, &mut |_, entry| {
                        want(&mut needed, &mut seen, entry.hash)
                    })
                    .is_ok();
            if walked {
                continue;
            }
            let manifest = self.manifest_shared(manifest_hash)?;
            for entry in manifest.entries.values() {
                if !matches!(entry.kind, EntryKind::Dir) {
                    want(&mut needed, &mut seen, entry.hash);
                }
            }
        }

        let mut sync = Durable::default();
        let blobs_dst = dest.dir().join("blobs");
        let whole_packs = o.notes && cut == tip;
        let packs = self.blobs().pack_files();
        if whole_packs && !packs.is_empty() {
            let dst_packs = blobs_dst.join("packs");
            sync.dir(&dst_packs)?;
            // The pack goes first and its index after: the index is what makes a pack exist.
            for (pack, idx) in &packs {
                for file in [pack, idx] {
                    let name = file
                        .file_name()
                        .ok_or_else(|| JigError::internal("a pack without a file name"))?;
                    let (_, bytes) = put(file, &dst_packs.join(name), o.share, &mut sync)?;
                    report.bytes_copied += bytes;
                    if file == pack {
                        report.packs_shared += 1;
                    }
                }
            }
            dest.mark_packs_allowed()?;
            dest.blobs().reload_packs();
        }

        // Manifests. A record goes as it is when what it rests on goes too; the rest, and what a
        // shared pack does not hold, is written again after the manifest before it.
        let mut previous = None;
        for hash in &manifests {
            if !dest.blobs().contains(hash) {
                let loose = crate::manifests::record_path(&self.blobs().root, hash);
                let carried = crate::manifests::loose_header(&self.blobs().root, hash).is_some();
                let kept_whole = fs::symlink_metadata(self.blobs().get_path(hash)).is_ok();
                if carried || kept_whole {
                    let (from, to) = match kept_whole {
                        true => (self.blobs().get_path(hash), dest.blobs().get_path(hash)),
                        false => (
                            loose,
                            crate::manifests::record_path(&dest.blobs().root, hash),
                        ),
                    };
                    if let Some(parent) = to.parent() {
                        sync.dir(parent)?;
                    }
                    if !kept_whole {
                        dest.mark_packs_allowed()?;
                    }
                    let (shared, bytes) = put(&from, &to, o.share, &mut sync)?;
                    report.bytes_copied += bytes;
                    if shared {
                        report.blobs_shared += 1;
                    } else {
                        report.blobs_copied += 1;
                    }
                } else if let Some(record) =
                    self.blobs().manifest_record(hash)?.filter(|_| !long_way())
                {
                    // A packed record goes as it is kept: what it rests on went before it.
                    let to = crate::manifests::record_path(&dest.blobs().root, hash);
                    if let Some(parent) = to.parent() {
                        sync.dir(parent)?;
                    }
                    dest.mark_packs_allowed()?;
                    let mut out = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o444)
                        .open(&to)?;
                    io::Write::write_all(&mut out, &record)?;
                    sync.files.push(to);
                    report.bytes_copied += record.len() as u64;
                    report.blobs_copied += 1;
                } else {
                    let tree = self.manifest_shared(hash)?;
                    match previous {
                        Some(previous) => dest.put_manifest_after(&previous, &tree)?,
                        None => dest.put_manifest(&tree)?,
                    };
                    report.blobs_copied += 1;
                }
                report.blobs += 1;
            }
            previous = Some(*hash);
        }

        for hash in &needed {
            let target = dest.blobs().get_path(hash);
            let loose = self.blobs().get_path(hash);
            if fs::symlink_metadata(&loose).is_ok() {
                let (shared, bytes) = put(&loose, &target, o.share, &mut sync)?;
                report.blobs += 1;
                report.bytes_copied += bytes;
                if shared {
                    report.blobs_shared += 1;
                } else {
                    report.blobs_copied += 1;
                }
            } else if whole_packs && dest.blobs().contains(hash) {
                // Held by a shared pack.
            } else {
                let bytes = self.read(hash)?;
                if let Some(parent) = target.parent() {
                    sync.dir(parent)?;
                }
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o444)
                    .open(&target)?;
                io::Write::write_all(&mut out, &bytes)?;
                sync.files.push(target);
                report.blobs += 1;
                report.blobs_copied += 1;
                report.packed_rebuilt += 1;
                report.bytes_copied += bytes.len() as u64;
            }
        }

        // The records. The manifest of each is in place; a record without notes keeps what it had.
        for mut record in records {
            if !o.notes
                && let Some(hash) = record.dossier.notes.take()
            {
                record.dossier.notes_redacted = Some(NotesRedacted {
                    reason: "not_copied".into(),
                    hash,
                    bytes: record.dossier.notes_bytes,
                });
                record.dossier.notes_bytes = 0;
                report.notes_withheld += 1;
            }
            if record.id == TxId(cut) {
                report.tip_manifest = record.manifest.to_hex();
            }
            dest.append_unsynced(&record)?;
            report.records += 1;
        }
        dest.sync_log()?;
        sync.flush(dest.dir())?;
        Ok(report)
    }
}

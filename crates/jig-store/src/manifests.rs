//! Where the manifest records of [`crate::mlist`] live: loose in `blobs/manifests/ab/<rest>` as they
//! are written, later inside packs. A record is found under the BLAKE3 of the canonical JSON it
//! keeps, so to everything else a manifest is still a blob that reads as that JSON.
//!
//! A manifest written whole as JSON (before format 4) stays as it is and can be the base of a record.

use jig_fs::os::OpenOptionsExt;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, JigError, Manifest, RelPath};

use crate::blobs::BlobStore;
use crate::cache::ByteLru;
use crate::copy::{Seen, Trees};
use crate::mlist;
use crate::pack::{Cache, PackSet, read_in};

type Result<T> = std::result::Result<T, JigError>;

/// The folder of the loose records, beside the content shards.
pub(crate) const DIR: &str = "manifests";

pub(crate) type Parsed = ByteLru<(PathBuf, Hash), Manifest>;

pub(crate) fn record_path(blobs: &Path, hash: &Hash) -> PathBuf {
    let hex = hash.to_hex();
    blobs.join(DIR).join(&hex[..2]).join(&hex[2..])
}

/// The header of the loose record of `hash`, reading no more than that.
pub(crate) fn loose_header(blobs: &Path, hash: &Hash) -> Option<mlist::Header> {
    let file = fs::File::open(record_path(blobs, hash)).ok()?;
    let mut head = Vec::with_capacity(mlist::HEADER_MAX);
    file.take(mlist::HEADER_MAX as u64)
        .read_to_end(&mut head)
        .ok()?;
    mlist::header(&head).ok()
}

/// Every loose record below `blobs`: hash, path, length on disk and time written. `pause` is called
/// all along.
pub(crate) fn list_records_in(
    blobs: &Path,
    pause: &dyn Fn(),
) -> Vec<(Hash, PathBuf, u64, SystemTime)> {
    let mut out = Vec::new();
    for shard in fs::read_dir(blobs.join(DIR))
        .into_iter()
        .flatten()
        .flatten()
    {
        pause();
        let Some(prefix) = shard.file_name().to_str().map(str::to_string) else {
            continue;
        };
        for file in fs::read_dir(shard.path()).into_iter().flatten().flatten() {
            let Some(rest) = file.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(hash) = Hash::from_hex(&format!("{prefix}{rest}")) else {
                continue;
            };
            let Ok(meta) = file.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if meta.is_file() {
                out.push((hash, file.path(), meta.len(), modified));
            }
        }
    }
    out
}

/// Where the records and the whole manifests under them are looked for.
pub(crate) struct Source<'a> {
    /// The `blobs/` folder.
    pub root: &'a Path,
    /// The packs, searched in order.
    pub sets: &'a [&'a PackSet],
    pub cache: &'a Mutex<Cache>,
}

impl Source<'_> {
    /// The record of `hash`, loose or packed.
    pub(crate) fn record(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        match fs::read(record_path(self.root, hash)) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for set in self.sets {
            if let Some(record) = set.manifest_record(hash)? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// A manifest kept as its whole JSON.
    fn whole(&self, hash: &Hash) -> Result<Manifest> {
        Manifest::from_bytes(&self.whole_bytes(hash)?)
    }

    fn whole_bytes(&self, hash: &Hash) -> Result<Vec<u8>> {
        let hex = hash.to_hex();
        let mut bytes = match fs::read(self.root.join(&hex[..2]).join(&hex[2..])) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        for set in self.sets {
            if bytes.is_none() {
                bytes = read_in(set, self.cache, hash)?;
            }
        }
        let bytes = bytes
            .ok_or_else(|| JigError::corrupt(format!("the base manifest {hash} is not stored")))?;
        if Hash::of(&bytes) != *hash {
            return Err(JigError::corrupt(format!(
                "blob {hash} does not match its hash"
            )));
        }
        Ok(bytes)
    }

    /// The record of `hash` the packs hold.
    fn packed(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        for set in self.sets {
            if let Some(record) = set.manifest_record(hash)? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }

    /// Checks that each of `listed`, records with the base each names, rebuilds the manifest it is
    /// named after, and tells `each` how it went; an error of `each` ends it. With `packed` it is the
    /// copy in the packs that is checked, also when there is a loose one. They are taken base first
    /// and one branch after another over a single tree, so a whole history costs its changes and
    /// one tree in memory.
    pub(crate) fn check_all(
        &self,
        listed: &[(Hash, Option<Hash>)],
        packed: bool,
        mut each: impl FnMut(&Hash, Result<()>) -> Result<()>,
    ) -> Result<()> {
        let kept = |hash: &Hash| match packed {
            true => self
                .packed(hash)?
                .map_or_else(|| self.record(hash), |r| Ok(Some(r))),
            false => self.record(hash),
        };
        let mut trees = Trees::new(kept, |hash: &Hash| self.whole_bytes(hash), true);
        trees.every_link = false;
        for i in base_first(listed) {
            let hash = &listed[i as usize].0;
            let walked = trees.visit(hash, &mut |_, _| {}, &mut |_, _| {});
            let found = match walked {
                Ok(Seen::Record) => Ok(()),
                // Whoever reads it has the last word, and says what is wrong.
                _ => kept(hash).and_then(|record| {
                    let record = record.ok_or_else(|| {
                        JigError::corrupt(format!("manifest {hash} is not stored"))
                    })?;
                    self.rebuild_from(record, hash, &[]).map(|_| ())
                }),
            };
            each(hash, found)?;
        }
        Ok(())
    }

    /// The tree and the canonical JSON of the record `hash`, checked against its name; `None` when
    /// no record keeps it. `held` spares the links below a tree it already holds.
    pub(crate) fn rebuild(
        &self,
        hash: &Hash,
        held: &[&Parsed],
    ) -> Result<Option<(Manifest, Vec<u8>)>> {
        match self.record(hash)? {
            Some(top) => self.rebuild_from(top, hash, held).map(Some),
            None => Ok(None),
        }
    }

    /// [`Source::rebuild`] with the record of `hash` at hand.
    fn rebuild_from(
        &self,
        top: Vec<u8>,
        hash: &Hash,
        held: &[&Parsed],
    ) -> Result<(Manifest, Vec<u8>)> {
        let project = self.root.parent().unwrap_or(self.root);
        let head = mlist::header(&top)?;
        let mut chain = vec![top];
        let mut next = head.base;
        let mut entries = loop {
            let Some(base) = next else {
                break Default::default();
            };
            let key = (project.to_path_buf(), base);
            if let Some(tree) = held.iter().find_map(|cache| cache.get(&key)) {
                break tree.entries.clone();
            }
            let Some(record) = self.record(&base)? else {
                break self.whole(&base)?.entries;
            };
            if chain.len() > usize::from(u8::MAX) {
                return Err(JigError::corrupt(format!(
                    "manifest {hash}: chain of records too long"
                )));
            }
            next = mlist::header(&record)?.base;
            chain.push(record);
        };
        for record in chain.iter().rev() {
            mlist::apply(record, &mut entries)?;
        }
        let tree = Manifest::from_entries(entries)?;
        let bytes = tree.canonical_bytes();
        if bytes.len() as u64 != head.size || Hash::of(&bytes) != *hash {
            return Err(JigError::corrupt(format!(
                "manifest {hash} does not match its hash (rebuilt from its records)"
            )));
        }
        Ok((tree, bytes))
    }
}

/// The places of `listed`, records with the base each names, in an order that takes each one after
/// its base and all that rests on it before going on: who walks them so never goes back further
/// than a chain is long.
pub(crate) fn base_first(listed: &[(Hash, Option<Hash>)]) -> Vec<u32> {
    const NONE: u32 = u32::MAX;
    let index: HashMap<&Hash, u32> = listed.iter().zip(0..).map(|((h, _), i)| (h, i)).collect();
    // What rests on each one, as a list threaded through `next`.
    let mut first = vec![NONE; listed.len()];
    let mut next = vec![NONE; listed.len()];
    let mut stack = Vec::new();
    for (i, (_, base)) in listed.iter().enumerate().rev() {
        match base.as_ref().and_then(|base| index.get(base)) {
            Some(&under) => next[i] = std::mem::replace(&mut first[under as usize], i as u32),
            None => stack.push(i as u32),
        }
    }
    drop(index);
    let mut seen = vec![false; listed.len()];
    let mut order = Vec::with_capacity(listed.len());
    // From those that rest on none of them; after that only damaged bases that go round are left.
    for start in std::iter::once(None).chain((0..listed.len() as u32).map(Some)) {
        stack.extend(start);
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i as usize], true) {
                continue;
            }
            order.push(i);
            let from = stack.len();
            let mut on = first[i as usize];
            while on != NONE {
                stack.push(on);
                on = next[on as usize];
            }
            stack[from..].reverse();
        }
    }
    order
}

/// The entry at `path` in a manifest kept as its whole JSON, without building the others. The bytes
/// are those of the manifest's name, the hash of its canonical JSON: compact, keys as serde writes
/// them and every entry starting with its `kind`. A quote inside a string is always escaped, so
/// `"<path>":{"kind":` after a `{` or a `,` can only be the key of that entry.
fn entry_in_json(bytes: &[u8], path: &RelPath) -> Result<Option<Entry>> {
    const TOP: &str = r#"{"entries":{"#;
    const VALUE: &str = r#"{"kind":"#;
    let text = match std::str::from_utf8(bytes) {
        Ok(text) if text.starts_with(TOP) => text,
        _ => return Ok(Manifest::from_bytes(bytes)?.entries.get(path).copied()),
    };
    let bad = |e: serde_json::Error| JigError::corrupt(format!("invalid manifest: {e}"));
    let needle = format!(
        "{}:{VALUE}",
        serde_json::to_string(path.as_str()).map_err(bad)?
    );
    // Before `TOP.len()` the text is the envelope, not a path.
    let found = text
        .match_indices(&needle)
        .find(|(at, _)| *at >= TOP.len() && matches!(bytes[at - 1], b'{' | b','));
    let Some((at, _)) = found else {
        return Ok(None);
    };
    let value = &bytes[at + needle.len() - VALUE.len()..];
    match serde_json::Deserializer::from_slice(value)
        .into_iter::<Entry>()
        .next()
    {
        Some(entry) => entry.map(Some).map_err(bad),
        None => Err(JigError::corrupt("invalid manifest: cut short")),
    }
}

/// The last manifests asked for one path without their tree, to tell a single read of an old change
/// from a walk over it. Ceiling: [`LOOKED_KEPT`] names (a folder path and a hash each), the oldest
/// leaving first; it is never emptied otherwise. It holds no content and answers nothing: who reads
/// is checked by the caller on every request, as before.
static LOOKED: Mutex<VecDeque<(PathBuf, Hash)>> = Mutex::new(VecDeque::new());
const LOOKED_KEPT: usize = 16;

/// Whether `key` was looked into lately; it is from now on.
fn looked_before(key: &(PathBuf, Hash)) -> bool {
    let mut looked = LOOKED.lock().unwrap_or_else(|e| e.into_inner());
    if looked.contains(key) {
        return true;
    }
    if looked.len() >= LOOKED_KEPT {
        looked.pop_front();
    }
    looked.push_back(key.clone());
    false
}

impl crate::Store {
    /// The entry at `path` of the manifest `hash`, as [`crate::Store::manifest_shared`] holds it.
    /// A tree already built answers; else only the records down to the first that names the path are
    /// read ([`crate::Store::manifest_entry`]). The second request on a manifest builds its tree, so
    /// that reading many files of one change costs one tree and not one walk each.
    pub fn manifest_lookup(&self, hash: &Hash, path: &RelPath) -> Result<Option<Entry>> {
        let key = (self.root.clone(), *hash);
        if crate::MANIFESTS.get(&key).is_none() && !looked_before(&key) {
            let found = self.manifest_entry(hash, path)?;
            // A tree drops an empty directory that has something inside: only it can tell.
            if found.is_none_or(|e| e.kind != EntryKind::Dir) {
                return Ok(found);
            }
        }
        Ok(self.manifest_shared(hash)?.entries.get(path).copied())
    }
    /// As [`crate::Store::manifest_lookup`], for a reader that looks at one path of many manifests
    /// (`jig.toml` of each version): a built tree answers, else the walk; it never builds a tree nor
    /// counts towards building one, so a `cat` right after still takes the walk.
    pub fn manifest_peek(&self, hash: &Hash, path: &RelPath) -> Result<Option<Entry>> {
        if let Some(tree) = crate::MANIFESTS.get(&(self.root.clone(), *hash)) {
            return Ok(tree.entries.get(path).copied());
        }
        let found = self.manifest_entry(hash, path)?;
        if found.is_none_or(|e| e.kind != EntryKind::Dir) {
            return Ok(found);
        }
        Ok(self.manifest_shared(hash)?.entries.get(path).copied())
    }
}

/// The manifests of consecutive changes, each written from what it changes. The canonical JSON is
/// put together from the piece of each entry, serialised once, so the name of a manifest costs
/// hashing it and not building it.
pub struct ManifestChain {
    /// The last link and the depth of its record.
    pub(crate) last: Option<(Hash, u8)>,
    pieces: std::collections::BTreeMap<RelPath, Box<[u8]>>,
    json: Vec<u8>,
}

fn piece(path: &RelPath, entry: &Entry) -> Result<Box<[u8]>> {
    let bad = |e: serde_json::Error| JigError::invalid(format!("manifest: {e}"));
    let mut out = serde_json::to_vec(path).map_err(bad)?;
    out.push(b':');
    serde_json::to_writer(&mut out, entry).map_err(bad)?;
    Ok(out.into_boxed_slice())
}

impl ManifestChain {
    /// A chain that goes on from `last`, whose tree is `tree` without redundant directories.
    pub(crate) fn new(last: Option<(Hash, u8)>, tree: &Manifest) -> Result<ManifestChain> {
        let pieces = (tree.entries.iter())
            .map(|(path, entry)| Ok((path.clone(), piece(path, entry)?)))
            .collect::<Result<_>>()?;
        Ok(ManifestChain {
            last,
            pieces,
            json: Vec::new(),
        })
    }

    /// The canonical hash and length after `changes`.
    fn name(&mut self, changes: &[Change]) -> Result<(Hash, u64)> {
        for change in changes {
            match &change.op {
                ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => {
                    self.pieces
                        .insert(change.path.clone(), piece(&change.path, e)?);
                }
                ChangeOp::Delete(_) => {
                    self.pieces.remove(&change.path);
                }
            }
        }
        self.json.clear();
        self.json.extend_from_slice(b"{\"entries\":{");
        for (i, piece) in self.pieces.values().enumerate() {
            if i > 0 {
                self.json.push(b',');
            }
            self.json.extend_from_slice(piece);
        }
        self.json.extend_from_slice(b"}}");
        Ok((Hash::of(&self.json), self.json.len() as u64))
    }
}

impl BlobStore {
    fn project_dir(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    fn source<'a>(&'a self, sets: &'a [&'a PackSet]) -> Source<'a> {
        Source {
            root: &self.root,
            sets,
            cache: self.cache,
        }
    }

    /// The tree of a manifest kept as records, its logical hash checked; `None` when it is kept
    /// whole or not at all. It is left only among the passing ones, so that whoever walks a history
    /// builds each version on the one before without filling the cache of those in use.
    pub(crate) fn rebuild_manifest(&self, hash: &Hash) -> Result<Option<(Arc<Manifest>, Vec<u8>)>> {
        let held = [&*crate::MANIFESTS, &*crate::PASSING];
        let found = self.with_packs(|set| self.source(&[set]).rebuild(hash, &held))?;
        let Some((tree, bytes)) = found else {
            return Ok(None);
        };
        let tree = Arc::new(tree);
        let key = (self.project_dir().to_path_buf(), *hash);
        crate::PASSING.insert(key, Arc::clone(&tree), crate::manifest_weight(&tree));
        Ok(Some((tree, bytes)))
    }

    /// The tree of a manifest as the files keep it now, checked, with nothing taken from the trees
    /// held in memory.
    pub(crate) fn tree_on_disk(&self, hash: &Hash) -> Result<Manifest> {
        match self.with_packs(|set| self.source(&[set]).rebuild(hash, &[]))? {
            Some((tree, _)) => Ok(tree),
            None => Manifest::from_bytes(&self.read(hash)?),
        }
    }

    /// The record of a manifest, loose or packed.
    pub(crate) fn manifest_record(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        self.with_packs(|set| self.source(&[set]).record(hash))
    }

    /// The tree and depth a record can be written against; `None` when `base` is not to be had.
    fn base_of(&self, base: &Hash) -> Option<(Arc<Manifest>, u8)> {
        let depth = match self.manifest_record(base).ok()? {
            Some(record) => mlist::header(&record).ok()?.depth,
            None => 0,
        };
        let key = (self.project_dir().to_path_buf(), *base);
        let tree = match crate::MANIFESTS
            .get(&key)
            .or_else(|| crate::PASSING.get(&key))
        {
            Some(tree) if self.contains(base) => tree,
            _ if depth > 0 || self.manifest_record(base).ok()?.is_some() => {
                self.rebuild_manifest(base).ok()??.0
            }
            _ => Arc::new(Manifest::from_bytes(&self.read(base).ok()?).ok()?),
        };
        Some((tree, depth))
    }

    /// Whether the manifest is stored and whole: storing it again has nothing to do.
    fn keeps_manifest(&self, hash: &Hash, size: u64) -> bool {
        if !self.has_content(hash, size) || self.check_loose(hash).is_err() {
            return false;
        }
        match fs::read(record_path(&self.root, hash)) {
            Ok(record) => {
                mlist::check(&record).is_ok_and(|h| h.base.is_none_or(|base| self.contains(&base)))
            }
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }

    /// Verifies a record built elsewhere (its base must be stored already) and stores it under
    /// `hash`; returns the tree it keeps. It is stored as it came unless its depth is not one over
    /// the record this store keeps of its base: a sender cannot know with which one a tree it
    /// sent before was kept, so that one is written again from here.
    pub(crate) fn put_record(
        &self,
        hash: &Hash,
        record: &[u8],
        charged: bool,
    ) -> Result<Arc<Manifest>> {
        let (base, depth) = mlist::manifest_record_base(record)?;
        let (under_tree, under) = match base {
            Some(base) => self
                .base_of(&base)
                .ok_or_else(|| JigError::not_found(format!("manifest {base} is not stored")))?,
            None => Default::default(),
        };
        let tree = Arc::new(mlist::manifest_from_record(record, &under_tree, hash)?);
        let size = mlist::header(record)?.size;
        if !self.keeps_manifest(hash, size) {
            match base {
                Some(base) if usize::from(depth) != usize::from(under) + 1 => {
                    let own = mlist::encode(&tree, size, Some((base, &under_tree, under)))?;
                    self.write_record(hash, &own, charged)?;
                }
                _ => self.write_record(hash, record, charged)?,
            }
        }
        Ok(tree)
    }

    fn write_record(&self, hash: &Hash, record: &[u8], charged: bool) -> Result<()> {
        let dest = record_path(&self.root, hash);
        let tmp = self.tmp_path();
        let finish = || -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&tmp)?;
            file.write_all(record)?;
            drop(file);
            self.publish_at(&tmp, &dest, hash, charged)
        };
        let result = finish();
        let _ = fs::remove_file(&tmp);
        result
    }

    /// Stores `tree` as its changes against `base`, a manifest this store holds (whole when there is
    /// none, or every [`mlist::FULL_EVERY`] links), and returns the hash of its canonical JSON.
    pub(crate) fn put_manifest(
        &self,
        tree: &Manifest,
        base: Option<(Hash, Option<&Manifest>)>,
        charged: bool,
    ) -> Result<Hash> {
        let name = mlist::manifest_name(tree)?;
        self.put_manifest_as(name, tree, base, charged)
    }

    /// [`BlobStore::put_manifest`] for who has the name of `tree` and its length at hand.
    pub(crate) fn put_manifest_as(
        &self,
        (hash, size): (Hash, u64),
        tree: &Manifest,
        base: Option<(Hash, Option<&Manifest>)>,
        charged: bool,
    ) -> Result<Hash> {
        if self.keeps_manifest(&hash, size) {
            return Ok(hash);
        }
        let record = match base.filter(|(base, _)| *base != hash) {
            Some((base, Some(held))) => {
                // The caller holds its tree: only how it is kept is asked.
                let depth = (self.contains(&base))
                    .then(|| self.manifest_depth(&base).ok())
                    .flatten();
                mlist::encode(tree, size, depth.map(|depth| (base, held, depth)))?
            }
            Some((base, None)) => {
                let held = self.base_of(&base);
                let held = held.as_ref().map(|(held, depth)| (base, &**held, *depth));
                mlist::encode(tree, size, held)?
            }
            None => mlist::encode(tree, size, None)?,
        };
        self.write_record(&hash, &record, charged)?;
        Ok(hash)
    }

    /// The next link of `chain`: `tree`, which `changes` make of the one before it.
    pub(crate) fn put_link(
        &self,
        chain: &mut ManifestChain,
        tree: &Manifest,
        changes: &[Change],
    ) -> Result<Hash> {
        let (hash, size) = chain.name(changes)?;
        let depth = if self.keeps_manifest(&hash, size) {
            self.manifest_depth(&hash)?
        } else {
            let base = chain.last.filter(|(base, _)| *base != hash);
            let record = mlist::encode_changes(tree, size, base, changes)?;
            self.write_record(&hash, &record, false)?;
            mlist::header(&record)?.depth
        };
        chain.last = Some((hash, depth));
        Ok(hash)
    }

    /// The manifest `hash` is kept against, when it is a record that has one.
    pub(crate) fn manifest_base(&self, hash: &Hash) -> Result<Option<Hash>> {
        match self.manifest_record(hash)? {
            Some(record) => Ok(mlist::header(&record)?.base),
            None => Ok(None),
        }
    }

    /// The depth of the record of `hash`: 0 for one kept whole.
    pub(crate) fn manifest_depth(&self, hash: &Hash) -> Result<u8> {
        match self.manifest_record(hash)? {
            Some(record) => Ok(mlist::header(&record)?.depth),
            None => Ok(0),
        }
    }

    /// See [`crate::Store::manifest_entry`].
    pub(crate) fn manifest_entry(&self, hash: &Hash, path: &RelPath) -> Result<Option<Entry>> {
        let mut at = *hash;
        for _ in 0..=u8::MAX {
            let Some(record) = self.manifest_record(&at)? else {
                return entry_in_json(&self.read_verified(&at)?, path);
            };
            if let Some(found) = mlist::find(&record, path)? {
                return Ok(found);
            }
            match mlist::header(&record)?.base {
                Some(base) => at = base,
                None => return Ok(None),
            }
        }
        Err(JigError::corrupt(format!(
            "manifest {hash}: chain of records too long"
        )))
    }

    /// Deletes the loose copy of `hash`, content or manifest record. What waits for a flush is
    /// flushed first: a queued file that is gone would fail a later [`BlobStore::sync`], which is
    /// somebody else's.
    pub fn remove_loose(&self, hash: &Hash) -> Result<()> {
        self.sync()?;
        let _ = self.unlink_loose(&self.get_path(hash));
        let _ = self.unlink_loose(&record_path(&self.root, hash));
        Ok(())
    }

    /// The loose records written at least `grace` ago: hash, path, length on disk and time.
    pub fn list_records(&self, grace: Duration) -> Vec<(Hash, PathBuf, u64, i64)> {
        self.list_records_pausing(grace, &|| {})
    }

    /// [`BlobStore::list_records`] that calls `pause` all along.
    pub fn list_records_pausing(
        &self,
        grace: Duration,
        pause: &dyn Fn(),
    ) -> Vec<(Hash, PathBuf, u64, i64)> {
        let now = SystemTime::now();
        let ns = |at: SystemTime| {
            at.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as i64)
        };
        list_records_in(&self.root, pause)
            .into_iter()
            .filter(|(_, _, _, at)| now.duration_since(*at).unwrap_or_default() >= grace)
            .map(|(hash, path, len, at)| (hash, path, len, ns(at)))
            .collect()
    }

    /// What a manifest refers to when it is kept as a record: the contents it sets and the base
    /// under it, whose own references count too. `None` when it is not a record.
    pub fn manifest_refs(&self, hash: &Hash) -> Result<Option<(Vec<Hash>, Option<Hash>)>> {
        let Some(record) = self.manifest_record(hash)? else {
            return Ok(None);
        };
        let contents = mlist::contents(&record)?;
        Ok(Some((contents, mlist::header(&record)?.base)))
    }
}

#[cfg(test)]
#[path = "lookup_tests.rs"]
mod lookup_tests;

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
//! the shared pack needs nothing the copy lacks. Otherwise each pack gives a new one with the records
//! of what the copy takes, carried as they are ([`PackSet::take`]), so nothing past the cut and no
//! withheld notes travel inside a pack, and nothing is decompressed to leave them out.
//! The trunk log is never shared: it is written record by record.

// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::tr;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blake3::hazmat::{
    ChainingValue, HasherExt, Mode, left_subtree_len, merge_subtrees_non_root, merge_subtrees_root,
};
use jig_types::{Entry, EntryKind, Hash, JigError, Manifest, NotesRedacted, RelPath, TxId};
use serde::{Deserialize, Serialize};

use crate::Store;
use crate::origin::ShareMode;
use crate::pack::{PackSet, Taken};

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
    /// Packs written with only what the copy takes (a cut or withheld notes).
    pub packs_written: u64,
    /// Packed contents encoded again, because what they were kept against stays.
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
        jig_fs::flush_batch(root, &self.files, &self.dirs)?;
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

/// Puts a whole pack in the folder `packs`; returns the bytes written. The pack goes first and its
/// index after: the index is what makes a pack exist.
fn put_pack(pack: &Path, packs: &Path, share: ShareMode, sync: &mut Durable) -> Result<u64> {
    let mut written = 0;
    for file in [pack, &pack.with_extension("idx")] {
        let name = file
            .file_name()
            .ok_or_else(|| JigError::internal("a pack without a file name"))?;
        written += put(file, &packs.join(name), share, sync)?.1;
    }
    Ok(written)
}

/// The most threads a copy reads and writes with.
const THREADS: usize = 3;

/// Runs `work` on up to [`THREADS`] stretches of `items`, each with its own result, in order.
pub(crate) fn in_threads<T: Sync, A: Default + Send>(
    items: &[T],
    work: impl Fn(&[T], &mut A) -> Result<()> + Sync,
) -> Result<Vec<A>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(THREADS);
    let one = |part: &[T]| {
        let mut out = A::default();
        work(part, &mut out).map(|()| out)
    };
    if threads < 2 || items.len() < 2 {
        return Ok(vec![one(items)?]);
    }
    std::thread::scope(|scope| {
        let running: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|part| {
                let one = &one;
                scope.spawn(move || one(part))
            })
            .collect();
        running
            .into_iter()
            .map(|t| {
                t.join()
                    .unwrap_or_else(|_| Err(JigError::internal("a thread of the copy stopped")))
            })
            .collect()
    })
}

/// The contents a stretch of the history names, each once.
#[derive(Default)]
struct Wanted {
    order: Vec<Hash>,
    seen: HashSet<Hash>,
}

impl Wanted {
    fn want(&mut self, hash: Hash) {
        if self.seen.insert(hash) {
            self.order.push(hash);
        }
    }
}

/// One file of the destination to write.
enum Job {
    /// A blob, whose bytes are checked against its name.
    Content(Hash),
    /// A loose manifest record, already checked by the walk.
    Record(Hash),
}

/// What a thread of jobs did.
#[derive(Default)]
struct Done {
    report: CopyReport,
    sync: Durable,
}

/// Writes `bytes` into a new read-only file.
fn write_new(to: &Path, bytes: &[u8], sync: &mut Durable) -> Result<()> {
    if let Some(parent) = to.parent() {
        sync.dir(parent)?;
    }
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(to)?;
    io::Write::write_all(&mut out, bytes)?;
    sync.files.push(to.to_path_buf());
    Ok(())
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
/// hashed, and no path may be a file and a directory: what rebuilding the tree checks. It holds one tree and the last
/// [`UNDO_STEPS`] changes, for as long as the walk lasts.
pub(crate) struct Trees<R, W> {
    /// The record of a manifest; `None` when it is kept whole.
    record: R,
    /// The verified bytes of a manifest kept whole.
    whole: W,
    verify: bool,
    /// With `verify`, hash also the links passed on the way, for `proven`.
    pub(crate) every_link: bool,
    /// With `verify`, the JSON of `entries`.
    text: Text,
    at: Option<Hash>,
    entries: BTreeMap<RelPath, Entry>,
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
            every_link: true,
            text: Text::default(),
            at: None,
            entries: BTreeMap::new(),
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
        self.text = Text::default();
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
                        self.text.set(path, &piece(path, e)?);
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
                            self.text.set(&path, &piece(&path, &e)?);
                        }
                        self.entries.insert(path.clone(), e)
                    }
                    None => {
                        self.text.remove(&path);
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
            if self.verify {
                self.no_clash(&before)?;
            }
            let from = self.at;
            self.undo.push(Step { from, before });
            self.at = Some(name);
            // The links under the one asked for that the walk passes anyway are proven on the way;
            // one that does not check is left to whoever reads it. Not those of a chain read from
            // its bottom: most were proven by whoever proved what is under them.
            if self.verify && self.every_link && held && name != hash {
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

    /// Refuses a path among the `touched` that is a file and also a directory of another.
    fn no_clash(&self, touched: &[(RelPath, Option<Entry>)]) -> Result<()> {
        let file = |at: &str| {
            let found = self.entries.get(at);
            found.is_some_and(|e| e.kind != EntryKind::Dir)
        };
        for (path, before) in touched {
            let path = path.as_str();
            if !self.entries.contains_key(path) {
                continue;
            }
            // Where there was one already, only becoming a file can clash.
            let new = before.is_none();
            let above = new && path.match_indices('/').any(|(i, _)| file(&path[..i]));
            let below = || {
                let under = format!("{path}/");
                let from = (Bound::Included(under.as_str()), Bound::Unbounded);
                let mut from = self.entries.range::<str, _>(from);
                from.next()
                    .is_some_and(|(p, _)| p.as_str().starts_with(&under))
            };
            if above || (file(path) && below()) {
                return Err(JigError::corrupt(format!(
                    "{path} is both a file and a directory"
                )));
            }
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
                            self.text.set(&path, &piece(&path, &e)?);
                        }
                        self.entries.insert(path.clone(), e);
                    }
                    None => {
                        self.text.remove(&path);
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
        self.text.json.len() as u64 == size && self.text.hash() == *hash
    }
}

/// The bytes of each subtree of BLAKE3 that a [`Text`] keeps: a power of two of chunks.
const BLOCK: usize = 4096;

/// Where the entries start in the canonical JSON.
const OPEN: &[u8] = b"{\"entries\":{";

/// The canonical JSON of the tree held, edited in place, and its BLAKE3 kept by subtrees: what a
/// change does not touch is neither written nor hashed again.
struct Text {
    paths: Vec<RelPath>,
    /// The length of the piece of each path.
    lens: Vec<u32>,
    json: Vec<u8>,
    blocks: Vec<ChainingValue>,
    /// Every byte from here on moved since the blocks were hashed.
    moved: usize,
    /// Blocks written over without moving anything.
    written: Vec<usize>,
}

impl Default for Text {
    fn default() -> Text {
        Text {
            paths: Vec::new(),
            lens: Vec::new(),
            json: [OPEN, b"}}"].concat(),
            blocks: Vec::new(),
            moved: 0,
            written: Vec::new(),
        }
    }
}

impl Text {
    /// Where the piece at `i` starts, or would.
    fn offset(&self, i: usize) -> usize {
        if i == self.lens.len() {
            // Past the last one: before the two braces that close, and after a comma if any.
            return self.json.len() - 2 + usize::from(i > 0);
        }
        OPEN.len() + i + self.lens[..i].iter().map(|n| *n as usize).sum::<usize>()
    }

    fn set(&mut self, path: &RelPath, piece: &[u8]) {
        match self.paths.binary_search(path) {
            Ok(i) => {
                let at = self.offset(i);
                let old = at..at + self.lens[i] as usize;
                if old.len() == piece.len() {
                    if !piece.is_empty() {
                        self.written
                            .extend(old.start / BLOCK..=(old.end - 1) / BLOCK);
                    }
                    self.json[old].copy_from_slice(piece);
                } else {
                    self.json.splice(old, piece.iter().copied());
                    self.lens[i] = piece.len() as u32;
                    self.moved = self.moved.min(at);
                }
            }
            Err(i) => {
                let at = self.offset(i);
                let from = if i < self.paths.len() {
                    self.json.splice(at..at, piece.iter().copied().chain(*b","));
                    at
                } else {
                    let end = self.json.len() - 2;
                    let comma = (i > 0).then_some(b',');
                    self.json
                        .splice(end..end, comma.into_iter().chain(piece.iter().copied()));
                    end
                };
                self.paths.insert(i, path.clone());
                self.lens.insert(i, piece.len() as u32);
                self.moved = self.moved.min(from);
            }
        }
    }

    fn remove(&mut self, path: &RelPath) {
        let Ok(i) = self.paths.binary_search(path) else {
            return;
        };
        let at = self.offset(i);
        let end = at + self.lens[i] as usize;
        // With its comma: the one after, or for the last the one before.
        let gone = if i + 1 < self.paths.len() {
            at..end + 1
        } else {
            at - usize::from(i > 0)..end
        };
        self.moved = self.moved.min(gone.start);
        self.json.drain(gone);
        self.paths.remove(i);
        self.lens.remove(i);
    }

    fn hash(&mut self) -> Hash {
        let len = self.json.len();
        if len <= BLOCK {
            self.blocks.clear();
            return Hash::of(&self.json);
        }
        let known = self.blocks.len();
        let count = len.div_ceil(BLOCK);
        self.blocks.resize(count, Default::default());
        let moved = (self.moved / BLOCK).min(known);
        let written = std::mem::take(&mut self.written);
        for i in written
            .into_iter()
            .filter(|i| *i < moved)
            .chain(moved..count)
        {
            let at = i * BLOCK;
            self.blocks[i] = blake3::Hasher::new()
                .set_input_offset(at as u64)
                .update(&self.json[at..(at + BLOCK).min(len)])
                .finalize_non_root();
        }
        self.moved = usize::MAX;
        let left = left_subtree_len(len as u64) as usize;
        let root = merge_subtrees_root(
            &self.subtree(0, left),
            &self.subtree(left, len - left),
            Mode::Hash,
        );
        Hash(*root.as_bytes())
    }

    fn subtree(&self, at: usize, len: usize) -> ChainingValue {
        if len <= BLOCK {
            return self.blocks[at / BLOCK];
        }
        let left = left_subtree_len(len as u64) as usize;
        merge_subtrees_non_root(
            &self.subtree(at, left),
            &self.subtree(at + left, len - left),
            Mode::Hash,
        )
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
}

impl Store {
    /// Does `jobs` into `dest`, several at a time.
    fn run(
        &self,
        dest: &Store,
        o: &CopyOptions,
        whole_packs: bool,
        jobs: &[Job],
        report: &mut CopyReport,
        sync: &mut Durable,
    ) -> Result<()> {
        let done = in_threads(jobs, |jobs, done: &mut Done| {
            for job in jobs {
                self.one(dest, o.share, whole_packs, job, done)?;
            }
            Ok(())
        })?;
        for Done {
            report: part,
            sync: written,
        } in done
        {
            report.blobs += part.blobs;
            report.blobs_shared += part.blobs_shared;
            report.blobs_copied += part.blobs_copied;
            report.packed_rebuilt += part.packed_rebuilt;
            report.bytes_copied += part.bytes_copied;
            sync.files.extend(written.files);
            sync.dirs.extend(written.dirs);
        }
        Ok(())
    }

    fn one(
        &self,
        dest: &Store,
        share: ShareMode,
        whole_packs: bool,
        job: &Job,
        Done { report, sync }: &mut Done,
    ) -> Result<()> {
        let (Job::Content(hash) | Job::Record(hash)) = job;
        let (from, to) = match job {
            Job::Content(_) => {
                if !whole_packs && dest.blobs().packed_contains(hash) {
                    return Ok(());
                }
                let loose = self.blobs().get_path(hash);
                // A damaged loose file that a pack also holds is only a cache: the pack counts.
                let sound = match fs::symlink_metadata(&loose) {
                    Ok(_) => self.blobs().check_loose(hash).map(|()| true),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(e.into()),
                };
                if matches!(sound, Ok(true)) {
                    (loose, dest.blobs().get_path(hash))
                } else if whole_packs && dest.blobs().contains(hash) {
                    // Held by a shared pack.
                    return Ok(());
                } else {
                    // Rebuilt from its pack and checked; what is nowhere sound is an error here.
                    let bytes = self.read(hash)?;
                    write_new(&dest.blobs().get_path(hash), &bytes, sync)?;
                    report.blobs += 1;
                    report.blobs_copied += 1;
                    report.packed_rebuilt += 1;
                    report.bytes_copied += bytes.len() as u64;
                    return Ok(());
                }
            }
            Job::Record(_) => (
                crate::manifests::record_path(&self.blobs().root, hash),
                crate::manifests::record_path(&dest.blobs().root, hash),
            ),
        };
        if let Some(parent) = to.parent() {
            sync.dir(parent)?;
        }
        crate::pack::looked(&from);
        let (shared, bytes) = match put(&from, &to, share, sync) {
            // Taken away since it was looked at: the pack that made it redundant went whole.
            Err(_) if crate::pack::is_gone(&from) && dest.blobs().packed_contains(hash) => {
                return Ok(());
            }
            done => done?,
        };
        report.blobs += 1;
        report.bytes_copied += bytes;
        if shared {
            report.blobs_shared += 1;
        } else {
            report.blobs_copied += 1;
        }
        Ok(())
    }

    /// Puts in `packs` what `goes` of the pack `pi` of `set`.
    fn take_pack(
        &self,
        set: &PackSet,
        pi: usize,
        goes: &(dyn Fn(&Hash) -> bool + Sync),
        packs: &Path,
        share: ShareMode,
        Done { report, sync }: &mut Done,
    ) -> Result<()> {
        match set.take(pi, goes, packs)? {
            Taken::Nothing => {}
            Taken::Whole => {
                set.packs[pi].check()?;
                report.bytes_copied += put_pack(&set.packs[pi].path, packs, share, sync)?;
                report.packs_shared += 1;
            }
            Taken::Part {
                name,
                bytes,
                rebuilt,
            } => {
                sync.files.push(packs.join(format!("{name}.idx")));
                report.packs_written += 1;
                report.packed_rebuilt += rebuilt;
                report.bytes_copied += bytes;
            }
        }
        Ok(())
    }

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
        let mut listed = HashSet::new();
        let mut manifests: Vec<(Hash, Option<Hash>)> = Vec::new();
        for record in &records {
            let mut chain = Vec::new();
            let mut next = Some(record.manifest);
            while let Some(hash) = next.filter(|h| listed.insert(*h)) {
                next = self.blobs().manifest_base(&hash)?;
                chain.push((hash, next));
            }
            manifests.extend(chain.into_iter().rev());
        }
        let whole_packs = o.notes && cut == tip;
        // A pack that goes whole is read once against the hash its index keeps of it (and the index
        // checks itself), so a damaged byte anywhere in it is told before the copy exists.
        let set = self.blobs().packs_snapshot();
        // One that does not even load is damage too: what it holds would be missing.
        if let Some(problem) = set.problems.first() {
            return Err(JigError::corrupt(format!("damaged pack: {problem}")));
        }
        if whole_packs {
            in_threads(&set.packs, |packs, _: &mut ()| {
                packs.iter().try_for_each(crate::pack::Pack::check)
            })?;
        }

        // Each manifest a copied record names must hash to its name: a record with a sound CRC can
        // still hold another tree. Each thread walks a stretch of the history.
        let mut opened = HashSet::new();
        let named_by_records: Vec<Hash> = records
            .iter()
            .map(|r| r.manifest)
            .filter(|h| opened.insert(*h))
            .collect();
        // A manifest no copied record names says paths and hashes the copy does not have: it stays,
        // and what is kept against it is written again. A copy of everything takes it.
        if !whole_packs {
            manifests.retain(|(hash, _)| opened.contains(hash));
        }
        let again: HashSet<Hash> = manifests
            .iter()
            .filter(|(_, base)| !whole_packs && base.is_some_and(|b| !opened.contains(&b)))
            .map(|(hash, _)| *hash)
            .collect();
        let walk = !long_way();
        let walked = in_threads(&named_by_records, |hashes, found: &mut Wanted| {
            let mut trees = Trees::new(
                |h: &Hash| self.blobs().manifest_record(h),
                |h: &Hash| self.blobs().read(h),
                true,
            );
            trees.every_link = false;
            for manifest_hash in hashes {
                let walked = walk
                    && trees
                        .visit(manifest_hash, &mut |_, _| {}, &mut |_, entry| {
                            found.want(entry.hash)
                        })
                        .is_ok();
                if walked {
                    continue;
                }
                // Read from disk and not from the trees kept, which would hide a damaged record.
                let manifest = self.blobs().tree_on_disk(manifest_hash)?;
                for entry in manifest.entries.values() {
                    if !matches!(entry.kind, EntryKind::Dir) {
                        found.want(entry.hash);
                    }
                }
            }
            Ok(())
        })?;
        for found in walked {
            for hash in found.order {
                want(&mut needed, &mut seen, hash);
            }
        }

        let mut sync = Durable::default();
        let blobs_dst = dest.dir().join("blobs");
        if whole_packs && !set.packs.is_empty() {
            let dst_packs = blobs_dst.join("packs");
            sync.dir(&dst_packs)?;
            for pack in &set.packs {
                report.bytes_copied += put_pack(&pack.path, &dst_packs, o.share, &mut sync)?;
                report.packs_shared += 1;
            }
            dest.mark_packs_allowed()?;
            dest.blobs().reload_packs();
        } else if !set.packs.is_empty() {
            let dst_packs = blobs_dst.join("packs");
            sync.dir(&dst_packs)?;
            let goes = |h: &Hash| seen.contains(h) || (opened.contains(h) && !again.contains(h));
            let order: Vec<usize> = (0..set.packs.len()).collect();
            let taken = in_threads(&order, |order, done: &mut Done| {
                for pi in order {
                    self.take_pack(&set, *pi, &goes, &dst_packs, o.share, done)?;
                }
                Ok(())
            })?;
            for Done {
                report: part,
                sync: written,
            } in taken
            {
                report.packs_shared += part.packs_shared;
                report.packs_written += part.packs_written;
                report.packed_rebuilt += part.packed_rebuilt;
                report.bytes_copied += part.bytes_copied;
                sync.files.extend(written.files);
            }
            dest.mark_packs_allowed()?;
            dest.blobs().reload_packs();
        }

        // Manifests. A record goes as it is when what it rests on goes too; the rest is written again
        // after the manifest before it.
        let mut previous: Option<Hash> = None;
        // How many links are under each: never more than its record had, so that those on top of one
        // written again stay within what a chain can have.
        let mut under: HashMap<Hash, usize> = HashMap::new();
        let mut jobs: Vec<Job> = Vec::new();
        for (hash, base) in &manifests {
            let mut rests_on = *base;
            if !dest.blobs().contains(hash) {
                let carried = crate::manifests::loose_header(&self.blobs().root, hash).is_some();
                let kept_whole = fs::symlink_metadata(self.blobs().get_path(hash)).is_ok();
                if again.contains(hash) || !(kept_whole || carried) {
                    // Written from the one before, which has to be there.
                    self.run(dest, o, whole_packs, &jobs, &mut report, &mut sync)?;
                    jobs.clear();
                    let tree = self.blobs().tree_on_disk(hash)?;
                    let depth = usize::from(self.blobs().manifest_depth(hash)?);
                    rests_on = previous.filter(|p| under.get(p).is_some_and(|n| *n < depth));
                    match rests_on {
                        Some(previous) => dest.put_manifest_after(&previous, &tree)?,
                        None => dest.put_manifest(&tree)?,
                    };
                    report.blobs_copied += 1;
                    report.blobs += 1;
                } else if kept_whole {
                    jobs.push(Job::Content(*hash));
                } else {
                    dest.mark_packs_allowed()?;
                    jobs.push(Job::Record(*hash));
                }
            }
            let links = rests_on.map_or(0, |b| under.get(&b).map_or(0, |n| n + 1));
            under.insert(*hash, links);
            previous = Some(*hash);
        }
        jobs.extend(needed.iter().map(|h| Job::Content(*h)));
        self.run(dest, o, whole_packs, &jobs, &mut report, &mut sync)?;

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

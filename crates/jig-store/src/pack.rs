//! Packs: immutable files that hold many blobs, some of them as deltas against other blobs.
//!
//! The hash of a blob is always the BLAKE3 of its full content; a pack only changes how the bytes are
//! kept. Loose blobs (`blobs/ab/<rest>`) stay the way new content is written (the hot path of `land`
//! is not slowed down); [`BlobStore::repack`] moves old loose blobs into one pack on request.
//!
//! Files, in `blobs/packs/`:
//! - `<name>.pack`: `JIGPACK2` followed by records. A record is `kind u8` (bit 0x01 delta, bit 0x02
//!   zstd), `size u64` (content length), `stored u64` (payload length on disk), the base hash (32
//!   bytes, deltas only) and the payload (the content itself, or a [`crate::delta`] against the
//!   base), as one zstd frame when the zstd bit is set. `JIGPACK1` packs have no compressed records;
//!   they are still read, and a merge rewrites their records.
//! - `<name>.idx`: `JIGPIDX1`, pack length, BLAKE3 of the pack, entry count, one entry per blob
//!   (hash, offset, size, stored, mtime, depth, base) sorted by hash, and a BLAKE3 of all of that.
//!   The index is written (atomically, durably) after the pack is complete and verified: **it is
//!   the commit point**. A pack without a valid index is ignored and cleaned up at the next open.
//!
//! Crash safety of a repack: the new pack is written to a temporary name and flushed, every blob in it
//! is read back and checked against its hash, only then is it renamed, its index published and the
//! directory flushed; the loose blobs and the old packs are deleted last. A crash at any point leaves
//! every blob readable (at worst stored twice until the next repack).

use jig_fs::os::{FileExt, OpenOptionsExt};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{Hash, JigError};
use serde::Serialize;

use crate::blobs::BlobStore;
use crate::delta;
use crate::manifests::{Source, loose_header};
use crate::mlist;
use crate::packidx::{IDX_ENTRY, IDX_HEADER, IDX_MAGIC, Index};
use crate::record::{self, MAX_DELTA_BLOB, MIN_DELTA_BLOB, Record};
use crate::zframe;

type Result<T> = std::result::Result<T, JigError>;

pub(crate) const PACK_MAGIC: &[u8; 8] = b"JIGPACK2";
/// The packs written before records could be compressed.
pub(crate) const PACK_MAGIC_V1: &[u8; 8] = b"JIGPACK1";
const KIND_DELTA: u8 = 1;
const KIND_ZSTD: u8 = 2;
/// The payload is a manifest record ([`crate::mlist`]), which names its own base and is compressed
/// inside; the index holds it as a whole content of the manifest's logical length.
const KIND_MANIFEST: u8 = 4;
const HDR_FULL: usize = 17;
const HDR_DELTA: usize = 49;
/// Reconstructed contents kept in memory (bases of recent chains).
const CACHE_BYTES: usize = 48 << 20;
/// What the server keeps between reads, for all its projects together. A content is looked for in
/// the packs of the project that asks before it is taken from here.
pub(crate) static SHARED_CACHE: std::sync::LazyLock<Mutex<Cache>> =
    std::sync::LazyLock::new(|| Mutex::new(Cache::new(32 << 20)));
/// Each blob of a series is read right after its base, so checking one needs little.
const SERIES_CACHE: usize = 16 << 20;
/// A series under both of these is written loose: many tiny uploads must not leave a pack each.
const SERIES_MIN_BLOBS: usize = 64;
const SERIES_MIN_BYTES: u64 = 1 << 20;
/// Without a hint from the history, a similar-sized neighbour is tried only up to this size.
const FALLBACK_MAX: u64 = 16 << 20;
const FALLBACK_MIN: u64 = 1024;
/// Default longest chain of deltas.
pub const DEFAULT_MAX_DEPTH: u8 = 50;

/// Where a blob lives inside a pack.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Entry {
    pub offset: u64,
    pub size: u64,
    pub stored: u64,
    pub mtime_ns: i64,
    /// 0: whole content; n: a delta whose chain down to a whole content is n long.
    pub depth: u8,
    /// The base of a delta (all zero for a whole content).
    pub base: Hash,
}

impl Entry {
    pub(crate) fn rec_len(&self) -> u64 {
        (if self.depth > 0 { HDR_DELTA } else { HDR_FULL }) as u64 + self.stored
    }
}

#[derive(Debug)]
pub(crate) struct Pack {
    pub name: String,
    file: File,
    pub pack_len: u64,
    pub pack_hash: Hash,
    pub path: PathBuf,
    /// Written as `JIGPACK1`.
    v1: bool,
    index: Index,
}

impl Pack {
    /// The pack at `path`, checked against its index.
    fn open(name: &str, path: PathBuf, index: Index) -> Result<Pack> {
        let file = File::open(&path)?;
        let mut magic = [0u8; 8];
        file.read_exact_at(&mut magic, 0)
            .map_err(|_| JigError::corrupt("pack too short"))?;
        let v1 = &magic == PACK_MAGIC_V1;
        if !(v1 || &magic == PACK_MAGIC) || file.metadata()?.len() != index.pack_len {
            return Err(JigError::corrupt("pack file does not match its index"));
        }
        Ok(Pack {
            name: name.to_string(),
            file,
            pack_len: index.pack_len,
            pack_hash: index.pack_hash,
            path,
            v1,
            index,
        })
    }

    /// Reads the whole file against the hash its index keeps of it.
    pub(crate) fn check(&self) -> Result<()> {
        Pass::start(self)?.finish()
    }

    fn read_raw(&self, e: &Entry) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; e.rec_len() as usize];
        self.file
            .read_exact_at(&mut buf, e.offset)
            .map_err(|err| JigError::corrupt(format!("pack {}: {err}", self.name)))?;
        Ok(buf)
    }

    /// The header of the record `buf`, checked against the index: the base (for a delta), where
    /// the payload starts and whether it is compressed.
    fn header(&self, e: &Entry, buf: &[u8]) -> Result<(Option<Hash>, usize, bool)> {
        let delta = e.depth > 0;
        let hdr = if delta { HDR_DELTA } else { HDR_FULL };
        let known = if self.v1 {
            KIND_DELTA
        } else {
            KIND_DELTA | KIND_ZSTD | KIND_MANIFEST
        };
        let size = u64::from_le_bytes(buf[1..9].try_into().unwrap_or_default());
        let stored = u64::from_le_bytes(buf[9..17].try_into().unwrap_or_default());
        let base = delta.then(|| {
            let mut b = [0u8; 32];
            b.copy_from_slice(&buf[17..49]);
            Hash(b)
        });
        if buf[0] & !known != 0
            || (buf[0] & KIND_DELTA != 0) != delta
            || size != e.size
            || stored != e.stored
            || base.is_some_and(|b| b != e.base)
        {
            return Err(JigError::corrupt(format!(
                "pack {}: the record at {} does not match its index",
                self.name, e.offset
            )));
        }
        Ok((base, hdr, buf[0] & KIND_ZSTD != 0))
    }

    /// Whether `e` keeps a manifest record.
    fn is_manifest(&self, e: &Entry) -> Result<bool> {
        let mut kind = [0u8];
        self.file
            .read_exact_at(&mut kind, e.offset)
            .map_err(|err| JigError::corrupt(format!("pack {}: {err}", self.name)))?;
        Ok(!self.v1 && kind[0] & KIND_MANIFEST != 0)
    }

    /// The base the manifest record `e` names, as far as its header can be read: `None` when it is a
    /// content.
    fn manifest_base(&self, e: &Entry) -> Result<Option<Option<Hash>>> {
        if !self.is_manifest(e)? {
            return Ok(None);
        }
        let mut head = [0u8; mlist::HEADER_MAX];
        let len = head.len().min(e.stored as usize);
        self.file
            .read_exact_at(&mut head[..len], e.offset + HDR_FULL as u64)
            .map_err(|err| JigError::corrupt(format!("pack {}: {err}", self.name)))?;
        Ok(Some(mlist::header(&head[..len]).ok().and_then(|h| h.base)))
    }

    /// The base (for a delta) and the payload of the record `e`, decompressed.
    fn read_record(&self, e: &Entry) -> Result<(Option<Hash>, Vec<u8>)> {
        let mut buf = self.read_raw(e)?;
        let (base, hdr, compressed) = self.header(e, &buf)?;
        let body = buf.split_off(hdr);
        let payload = match record::unpack(&body, compressed, base.is_some(), e.size)
            .map_err(|err| self.damaged(e, &err))?
        {
            Cow::Owned(out) => out,
            Cow::Borrowed(_) => body,
        };
        Ok((base, payload))
    }

    /// Bytes `off..end` of the whole record `e` (`end` within its size).
    fn read_full_range(&self, e: &Entry, off: u64, end: u64) -> Result<Vec<u8>> {
        let buf = self.read_raw(e)?;
        let (_, hdr, compressed) = self.header(e, &buf)?;
        if compressed {
            return zframe::range(&buf[hdr..], off, end);
        }
        buf[hdr..]
            .get(off as usize..end as usize)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| self.wrong_length(e))
    }

    fn wrong_length(&self, e: &Entry) -> JigError {
        JigError::corrupt(format!(
            "pack {}: wrong length in the record at {}",
            self.name, e.offset
        ))
    }

    fn damaged(&self, e: &Entry, why: &JigError) -> JigError {
        JigError::corrupt(format!(
            "pack {}: the record at {}: {}",
            self.name, e.offset, why.message
        ))
    }
}

/// The packs of a store and where each blob is.
#[derive(Debug, Default)]
pub(crate) struct PackSet {
    pub packs: Vec<Pack>,
    totals: OnceLock<(u64, u64)>,
    /// Packs that were skipped because their index or file is damaged.
    pub problems: Vec<String>,
    /// The `blobs/` folder, where the loose records under a packed one are.
    root: PathBuf,
    /// Which loading this is: what was read from it is kept under this number, so that opening the
    /// files again reads them again.
    id: u64,
}

static LOADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn encode_idx(pack_len: u64, pack_hash: &Hash, entries: &[(Hash, Entry)]) -> Vec<u8> {
    let mut sorted: Vec<&(Hash, Entry)> = entries.iter().collect();
    sorted.sort_by_key(|(h, _)| *h);
    let mut out = Vec::with_capacity(IDX_HEADER + sorted.len() * IDX_ENTRY + 32);
    out.extend_from_slice(IDX_MAGIC);
    out.extend_from_slice(&pack_len.to_le_bytes());
    out.extend_from_slice(&pack_hash.0);
    out.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for (h, e) in sorted {
        out.extend_from_slice(&h.0);
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&e.size.to_le_bytes());
        out.extend_from_slice(&e.stored.to_le_bytes());
        out.extend_from_slice(&(e.mtime_ns as u64).to_le_bytes());
        out.push(e.depth);
        out.extend_from_slice(&e.base.0);
    }
    let sum = blake3::hash(&out);
    out.extend_from_slice(sum.as_bytes());
    out
}

impl PackSet {
    /// Loads every pack with a valid index in `dir` (or only those named in `only`).
    pub(crate) fn load(dir: &Path, only: Option<&[String]>) -> PackSet {
        let mut set = PackSet {
            root: dir.parent().unwrap_or(dir).to_path_buf(),
            id: LOADED.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ..PackSet::default()
        };
        let Ok(rd) = fs::read_dir(dir) else {
            return set;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_str()?.to_string();
                n.strip_suffix(".idx").map(str::to_string)
            })
            .filter(|n| only.is_none_or(|o| o.contains(n)))
            .collect();
        names.sort();
        for name in names {
            if let Err(e) = set.add(dir, &name) {
                set.problems.push(format!("{name}: {}", e.message));
            }
        }
        set
    }

    /// The manifest record a pack holds for `hash`.
    pub(crate) fn manifest_record(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let Some((pi, e)) = self.find(hash)? else {
            return Ok(None);
        };
        let pack = &self.packs[pi];
        if !pack.is_manifest(&e)? {
            return Ok(None);
        }
        let mut buf = pack.read_raw(&e)?;
        let (_, hdr, _) = pack.header(&e, &buf)?;
        Ok(Some(buf.split_off(hdr)))
    }

    fn add(&mut self, dir: &Path, name: &str) -> Result<()> {
        let index = Index::open(&dir.join(format!("{name}.idx")))?;
        let pack = Pack::open(name, dir.join(format!("{name}.pack")), index)?;
        self.packs.push(pack);
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.packs.iter().all(|p| p.index.is_empty())
    }

    /// The pack that holds `hash` and its entry there. A content in several packs is read from the
    /// last of them.
    pub(crate) fn find(&self, hash: &Hash) -> Result<Option<(usize, Entry)>> {
        for (pi, pack) in self.packs.iter().enumerate().rev() {
            if let Some(e) = pack.index.find(hash)? {
                return Ok(Some((pi, e)));
            }
        }
        Ok(None)
    }

    /// Every content of the packs once, in hash order, from the pack [`PackSet::find`] would give.
    /// The indexes are streamed: nothing but a chunk of each is in memory.
    pub(crate) fn walk(&self) -> impl Iterator<Item = Result<(Hash, usize, Entry)>> + '_ {
        let mut walks: Vec<_> = self
            .packs
            .iter()
            .map(|p| p.index.walk().peekable())
            .collect();
        std::iter::from_fn(move || {
            let mut least: Option<(Hash, usize)> = None;
            for (pi, walk) in walks.iter_mut().enumerate() {
                match walk.peek() {
                    Some(Ok((h, _))) if least.is_none_or(|(l, _)| *h <= l) => {
                        least = Some((*h, pi));
                    }
                    Some(Err(_)) => return walk.next()?.err().map(Err),
                    _ => {}
                }
            }
            let (hash, pi) = least?;
            let mut found = None;
            for (i, walk) in walks.iter_mut().enumerate() {
                let same = walk.next_if(|r| r.as_ref().is_ok_and(|(h, _)| *h == hash));
                if i == pi {
                    found = same;
                }
            }
            found.map(|r| r.map(|(_, e)| (hash, pi, e)))
        })
    }

    /// The contents [`PackSet::find`] reads from pack `pi`, in the order they are in its file.
    pub(crate) fn in_file_order(&self, pi: usize) -> Result<Vec<(Hash, Entry)>> {
        let mut out = Vec::new();
        'entries: for found in self.packs[pi].index.walk() {
            let (hash, e) = found?;
            for later in &self.packs[pi + 1..] {
                if later.index.find(&hash)?.is_some() {
                    continue 'entries;
                }
            }
            out.push((hash, e));
        }
        out.sort_by_key(|(_, e)| e.offset);
        Ok(out)
    }

    /// The bytes of the pack files.
    pub(crate) fn pack_bytes(&self) -> u64 {
        self.packs.iter().map(|p| p.pack_len).sum()
    }

    /// How many contents the packs hold and what they weigh, counted once per loading.
    fn totals(&self) -> (u64, u64) {
        *self.totals.get_or_init(|| {
            self.walk()
                .map_while(Result::ok)
                .fold((0, 0), |(n, bytes), (_, _, e)| (n + 1, bytes + e.size))
        })
    }
}

impl PackSet {
    /// The base and the payload of the record `e` of pack `pi`, its header checked against the
    /// index: for who follows a chain down from its base and applies each delta once.
    pub(crate) fn record_at(&self, pi: usize, e: &Entry) -> Result<(Option<Hash>, Vec<u8>)> {
        self.packs[pi].read_record(e)
    }
}

/// Each content, by pack and hash: its bytes, when it was last asked for, and whether they were
/// compared with that hash. The links rebuilt on the way to another content go in without it.
type Held = HashMap<(u64, Hash), (Arc<Vec<u8>>, Instant, bool)>;

/// Reconstructed contents kept in memory, oldest out first.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    map: Held,
    order: VecDeque<(u64, Hash)>,
    bytes: usize,
    cap: usize,
}

impl Cache {
    pub(crate) fn new(cap: usize) -> Cache {
        Cache {
            cap,
            ..Cache::default()
        }
    }

    /// Lets go of what nobody asked for in the last `after`. Whether anything left.
    pub(crate) fn release_unused(&mut self, after: Duration) -> bool {
        let before = self.map.len();
        self.map.retain(|_, (_, used, _)| used.elapsed() < after);
        if self.map.len() == before {
            return false;
        }
        self.order.retain(|key| self.map.contains_key(key));
        self.bytes = self.map.values().map(|(data, ..)| data.len()).sum();
        self.map.shrink_to_fit();
        self.order.shrink_to_fit();
        true
    }

    /// The bytes held for `key` and whether they were compared with its hash. Unchecked, they are
    /// only good to apply a delta on: the result of that is checked. To serve them, [`held`].
    fn get(&mut self, key: (u64, Hash)) -> Option<(Arc<Vec<u8>>, bool)> {
        let (data, used, checked) = self.map.get_mut(&key)?;
        *used = Instant::now();
        Some((Arc::clone(data), *checked))
    }

    /// `data`, held for `key`, was compared with its hash.
    fn passed(&mut self, key: (u64, Hash), data: &Arc<Vec<u8>>) {
        if let Some((held, _, checked)) = self.map.get_mut(&key)
            && Arc::ptr_eq(held, data)
        {
            *checked = true;
        }
    }

    fn insert(&mut self, key: (u64, Hash), data: Arc<Vec<u8>>, checked: bool) {
        if data.len() > self.cap / 4 || self.map.contains_key(&key) {
            return;
        }
        while self.bytes + data.len() > self.cap {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some((d, ..)) = self.map.remove(&old) {
                self.bytes -= d.len();
            }
        }
        self.bytes += data.len();
        self.order.push_back(key);
        self.map.insert(key, (data, Instant::now(), checked));
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The content the cache holds for `hash`, compared with that name before it is first handed out as
/// that content. A copy that is not what it says is not handed out: who asked rebuilds it and fails.
fn held(cache: &Mutex<Cache>, set: u64, hash: &Hash) -> Option<Arc<Vec<u8>>> {
    let (data, checked) = locked(cache).get((set, *hash))?;
    if !checked {
        if Hash::of(&data) != *hash {
            return None;
        }
        locked(cache).passed((set, *hash), &data);
    }
    Some(data)
}

/// Reads `hash` from `set`, rebuilding it from its chain of deltas and checking its hash.
/// `Ok(None)` when no pack holds it.
pub(crate) fn read_in(set: &PackSet, cache: &Mutex<Cache>, hash: &Hash) -> Result<Option<Vec<u8>>> {
    let Some((pi, entry)) = set.find(hash)? else {
        return Ok(None);
    };
    if let Some(hit) = held(cache, set.id, hash) {
        return Ok(Some((*hit).clone()));
    }
    let mut chain: Vec<(Hash, Entry, Vec<u8>)> = Vec::new();
    let (mut cur, mut cur_pi, mut cur_e) = (*hash, pi, entry);
    let mut data: Arc<Vec<u8>>;
    let mut fresh_base: Option<(Hash, Arc<Vec<u8>>)> = None;
    loop {
        if chain.len() > 300 {
            return Err(JigError::corrupt(format!(
                "blob {hash}: chain of deltas too long"
            )));
        }
        if set.packs[cur_pi].is_manifest(&cur_e)? {
            let source = Source {
                root: &set.root,
                sets: &[set],
                cache,
            };
            let (_, bytes) = source
                .rebuild(&cur, &[&crate::MANIFESTS, &crate::PASSING])?
                .ok_or_else(|| JigError::corrupt(format!("manifest {cur} is not stored")))?;
            data = Arc::new(bytes);
            break;
        }
        let (base, payload) = set.packs[cur_pi].read_record(&cur_e)?;
        let Some(base) = base else {
            data = Arc::new(payload);
            if data.len() as u64 != cur_e.size {
                return Err(JigError::corrupt(format!(
                    "blob {cur}: wrong length in its pack"
                )));
            }
            fresh_base = Some((cur, data.clone()));
            break;
        };
        chain.push((cur, cur_e, payload));
        if let Some((hit, _)) = locked(cache).get((set.id, base)) {
            data = hit;
            break;
        }
        let Some((bpi, be)) = set.find(&base)? else {
            return Err(JigError::corrupt(format!(
                "blob {cur} is a delta against {base}, which is not stored"
            )));
        };
        (cur, cur_pi, cur_e) = (base, bpi, be);
    }
    let mut done: Vec<(Hash, Arc<Vec<u8>>)> = Vec::new();
    for (h, e, payload) in chain.iter().rev() {
        let next = delta::apply(&data, payload)?;
        if next.len() as u64 != e.size {
            return Err(JigError::corrupt(format!(
                "blob {h}: wrong length after its delta"
            )));
        }
        data = Arc::new(next);
        done.push((*h, data.clone()));
    }
    if Hash::of(&data) != *hash {
        return Err(JigError::corrupt(format!(
            "blob {hash} does not match its hash (read from a pack)"
        )));
    }
    {
        let mut c = locked(cache);
        if let Some((h, d)) = fresh_base {
            c.insert((set.id, h), d, h == *hash);
        }
        for (h, d) in done {
            c.insert((set.id, h), d, h == *hash);
        }
    }
    drop(chain);
    Ok(Some(Arc::try_unwrap(data).unwrap_or_else(|a| (*a).clone())))
}

/// Up to `len` bytes of blob `hash` from `off`, without rebuilding the whole content: only the delta
/// payloads along the chain are read. `Ok(None)` when no pack holds the blob.
pub(crate) fn read_range_in(
    set: &PackSet,
    hash: &Hash,
    off: u64,
    len: usize,
) -> Result<Option<Vec<u8>>> {
    read_range_depth(set, hash, off, len, 0)
}

fn read_range_depth(
    set: &PackSet,
    hash: &Hash,
    off: u64,
    len: usize,
    depth: usize,
) -> Result<Option<Vec<u8>>> {
    let Some((pi, e)) = set.find(hash)? else {
        return Ok(None);
    };
    if depth > 300 {
        return Err(JigError::corrupt(format!(
            "blob {hash}: chain of deltas too long"
        )));
    }
    let end = off.saturating_add(len as u64).min(e.size);
    if off >= end {
        return Ok(Some(Vec::new()));
    }
    if e.depth == 0 {
        return Ok(Some(set.packs[pi].read_full_range(&e, off, end)?));
    }
    let (base, payload) = set.packs[pi].read_record(&e)?;
    let Some(base) = base else {
        return Err(set.packs[pi].wrong_length(&e));
    };
    let (_, _, mut pos) = delta::header(&payload)?;
    let mut out = Vec::with_capacity((end - off) as usize);
    let mut at = 0u64; // position in the target of the op being read
    while at < end {
        let Some(op) = delta::next_op(&payload, &mut pos)? else {
            break;
        };
        let n = match &op {
            delta::Op::Insert(l) => l.len() as u64,
            delta::Op::Copy { len, .. } => *len as u64,
        };
        let (lo, hi) = (at.max(off), (at + n).min(end));
        if lo < hi {
            let inner = lo - at;
            match op {
                delta::Op::Insert(l) => {
                    out.extend_from_slice(&l[inner as usize..(inner + hi - lo) as usize])
                }
                delta::Op::Copy { off: boff, .. } => {
                    let part = read_range_depth(
                        set,
                        &base,
                        boff as u64 + inner,
                        (hi - lo) as usize,
                        depth + 1,
                    )?
                    .ok_or_else(|| {
                        JigError::corrupt(format!("base {base} of {hash} is not stored"))
                    })?;
                    out.extend_from_slice(&part);
                }
            }
        }
        at += n;
    }
    if out.len() as u64 != end - off {
        return Err(JigError::corrupt(format!(
            "blob {hash}: delta shorter than its content"
        )));
    }
    Ok(Some(out))
}

/// Pack length, pack hash and entries.
type Parts = (u64, Hash, Vec<(Hash, Entry)>);

/// Writes a pack record by record.
struct Writer {
    out: Option<BufWriter<File>>,
    hasher: blake3::Hasher,
    offset: u64,
    entries: Vec<(Hash, Entry)>,
    zstd: zframe::Compressor,
}

impl Writer {
    fn create(path: Option<&Path>) -> Result<Writer> {
        let out = match path {
            Some(p) => Some(BufWriter::with_capacity(
                1 << 20,
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o444)
                    .open(p)?,
            )),
            None => None,
        };
        let mut w = Writer {
            out,
            hasher: blake3::Hasher::new(),
            offset: 0,
            entries: Vec::new(),
            zstd: zframe::Compressor::new()?,
        };
        w.write(PACK_MAGIC)?;
        Ok(w)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.hasher.update(bytes);
        self.offset += bytes.len() as u64;
        if let Some(o) = &mut self.out {
            o.write_all(bytes)?;
        }
        Ok(())
    }

    fn add(
        &mut self,
        hash: Hash,
        size: u64,
        mtime_ns: i64,
        base: Option<(Hash, u8)>,
        payload: &[u8],
    ) -> Result<Entry> {
        let frame = self.zstd.shrink(payload, size)?;
        let compressed = frame.is_some();
        let payload = frame.as_deref().unwrap_or(payload);
        self.append(hash, size, mtime_ns, base, compressed, payload)
    }

    /// Writes a record whose payload is already as it goes to disk.
    fn append(
        &mut self,
        hash: Hash,
        size: u64,
        mtime_ns: i64,
        base: Option<(Hash, u8)>,
        compressed: bool,
        payload: &[u8],
    ) -> Result<Entry> {
        let offset = self.offset;
        let mut kind = if base.is_some() { KIND_DELTA } else { 0 };
        if compressed {
            kind |= KIND_ZSTD;
        }
        let mut rec = Vec::with_capacity(HDR_DELTA);
        rec.push(kind);
        rec.extend_from_slice(&size.to_le_bytes());
        rec.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        if let Some((b, _)) = base {
            rec.extend_from_slice(&b.0);
        }
        self.write(&rec)?;
        self.write(payload)?;
        let e = Entry {
            offset,
            size,
            stored: payload.len() as u64,
            mtime_ns,
            depth: base.map_or(0, |(_, d)| d),
            base: base.map_or(Hash([0; 32]), |(b, _)| b),
        };
        self.entries.push((hash, e));
        Ok(e)
    }

    /// Writes a manifest record; `size` is the length of the manifest it keeps.
    fn add_manifest(&mut self, hash: Hash, size: u64, mtime_ns: i64, record: &[u8]) -> Result<()> {
        let offset = self.offset;
        let mut head = [0u8; HDR_FULL];
        head[0] = KIND_MANIFEST;
        head[1..9].copy_from_slice(&size.to_le_bytes());
        head[9..17].copy_from_slice(&(record.len() as u64).to_le_bytes());
        self.write(&head)?;
        self.write(record)?;
        let e = Entry {
            offset,
            size,
            stored: record.len() as u64,
            mtime_ns,
            depth: 0,
            base: Hash([0; 32]),
        };
        self.entries.push((hash, e));
        Ok(())
    }

    /// Copies a record of another `JIGPACK2` pack as it is (a delta stays a delta).
    fn add_raw(&mut self, hash: Hash, old: &Entry, raw: &[u8]) -> Result<()> {
        let offset = self.offset;
        self.write(raw)?;
        self.entries.push((hash, Entry { offset, ..*old }));
        Ok(())
    }

    /// Flushes and syncs; returns the pack length and hash.
    fn finish(mut self) -> Result<Parts> {
        if let Some(mut o) = self.out.take() {
            o.flush()?;
            let f = o.into_inner().map_err(|e| JigError::from(e.into_error()))?;
            jig_fs::full_fsync(&f)?;
            step("pack");
        }
        let hash = Hash(*self.hasher.finalize().as_bytes());
        Ok((self.offset, hash, self.entries))
    }
}

/// How much of a pack is read at a time to carry it.
const CARRY_CHUNK: usize = 1 << 20;

/// A pack file read once from its start, hashed as it goes.
struct Pass<'a> {
    pack: &'a Pack,
    file: File,
    hasher: blake3::Hasher,
    buf: Vec<u8>,
    at: u64,
}

impl<'a> Pass<'a> {
    fn start(pack: &'a Pack) -> Result<Pass<'a>> {
        Ok(Pass {
            pack,
            file: File::open(&pack.path)?,
            hasher: blake3::Hasher::new(),
            buf: vec![0; CARRY_CHUNK],
            at: 0,
        })
    }

    /// Reads on up to `end`, handing the bytes to `out` if there is one.
    fn go(&mut self, end: u64, mut out: Option<&mut Writer>) -> Result<()> {
        while self.at < end {
            let n = (end - self.at).min(self.buf.len() as u64) as usize;
            self.read(n)?;
            if let Some(w) = &mut out {
                w.write(&self.buf[..n])?;
            }
        }
        Ok(())
    }

    /// The next `n` bytes, left at the start of the buffer.
    fn read(&mut self, n: usize) -> Result<()> {
        self.file
            .read_exact(&mut self.buf[..n])
            .map_err(|e| JigError::corrupt(format!("pack {}: {e}", self.pack.name)))?;
        self.hasher.update(&self.buf[..n]);
        self.at += n as u64;
        Ok(())
    }

    /// Carries the record of `hash` into `out` as it is, its header checked against the index.
    fn carry(&mut self, hash: Hash, e: &Entry, out: &mut Writer) -> Result<()> {
        if e.offset < self.at {
            return Err(self.pack.wrong_length(e));
        }
        self.go(e.offset, None)?;
        let header = if e.depth > 0 { HDR_DELTA } else { HDR_FULL };
        self.read(header)?;
        self.pack.header(e, &self.buf[..header])?;
        let offset = out.offset;
        out.write(&self.buf[..header])?;
        self.go(e.offset + e.rec_len(), Some(out))?;
        out.entries.push((hash, Entry { offset, ..*e }));
        Ok(())
    }

    /// Reads what is left and checks the whole file against the hash its index keeps.
    fn finish(mut self) -> Result<()> {
        self.go(self.pack.pack_len, None)?;
        if Hash(*self.hasher.finalize().as_bytes()) != self.pack.pack_hash {
            return Err(JigError::corrupt(format!(
                "pack {} does not match its index",
                self.pack.name
            )));
        }
        Ok(())
    }
}

/// What a copy takes of a pack.
pub(crate) enum Taken {
    Nothing,
    /// All of it: the file goes as it is, and still has to be checked against its index.
    Whole,
    /// A new pack with what goes and nothing else.
    Part {
        name: String,
        bytes: u64,
        /// Deltas against something that stays, encoded again.
        rebuilt: u64,
    },
}

impl PackSet {
    /// Writes in `dir` a pack with the contents read from pack `pi` that `goes` says, and only them:
    /// no byte and no name of the others. The records go as they are kept, so nothing is
    /// decompressed; the source is read once, start to end, and checked against its hash in that
    /// same reading. A delta against something that stays is encoded again, against the nearest
    /// content under it that goes. `goes` must also say yes to the manifests under a manifest.
    ///
    /// The pack is flushed; its index, written after it, is for the caller to flush.
    pub(crate) fn take(
        &self,
        pi: usize,
        goes: &(dyn Fn(&Hash) -> bool + Sync),
        dir: &Path,
    ) -> Result<Taken> {
        let pack = &self.packs[pi];
        let mut held = self.in_file_order(pi)?;
        // The records say all there is in the file: with none left out it holds nothing else.
        let known: u64 = held.iter().map(|(_, e)| e.rec_len()).sum();
        let all = known + PACK_MAGIC.len() as u64 == pack.pack_len;
        held.retain(|(h, _)| goes(h));
        if held.is_empty() {
            return Ok(Taken::Nothing);
        }
        let kept: u64 = held.iter().map(|(_, e)| e.rec_len()).sum();
        let (whole, again): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|(_, e)| e.depth == 0 || goes(&e.base));
        if all && kept == known && again.is_empty() {
            return Ok(Taken::Whole);
        }
        let tmp = dir.join(format!("{}.part.tmp", pack.name));
        let mut out = Writer::create(Some(&tmp))?;
        let mut pass = Pass::start(pack)?;
        for (hash, e) in &whole {
            pass.carry(*hash, e, &mut out)?;
        }
        // Damage anywhere in the file stops the copy, also in what it does not take: what is damaged
        // cannot be told from here, and a project with a damaged pack needs mending, not a copy.
        pass.finish().map_err(|e| {
            JigError::corrupt(format!(
                "{}: it is damaged, maybe in something this copy does not take; nothing was copied",
                e.message
            ))
        })?;
        let rebuilt = again.len() as u64;
        for (hash, e) in again {
            self.encode_again(hash, &e, goes, &mut out)?;
        }
        let (bytes, hash, entries) = out.finish()?;
        let name = hash.to_hex()[..16].to_string();
        jig_fs::rename(&tmp, dir.join(format!("{name}.pack")))?;
        jig_fs::write_atomic(
            &dir.join(format!("{name}.idx")),
            &encode_idx(bytes, &hash, &entries),
            jig_fs::WriteOptions {
                mode: 0o444,
                durable: false,
            },
        )?;
        Ok(Taken::Part {
            name,
            bytes,
            rebuilt,
        })
    }

    fn encode_again(
        &self,
        hash: Hash,
        e: &Entry,
        goes: &(dyn Fn(&Hash) -> bool + Sync),
        out: &mut Writer,
    ) -> Result<()> {
        let read = |h: &Hash| {
            read_in(self, &SHARED_CACHE, h)?
                .ok_or_else(|| JigError::corrupt(format!("blob {h} is not stored")))
        };
        let content = read(&hash)?;
        // Down its chain, which `read` has just followed to the end.
        let mut under = Some(*e);
        while let Some(at) = under.filter(|at| at.depth > 0) {
            under = self.find(&at.base)?.map(|(_, e)| e);
            if goes(&at.base) {
                if let Some(base) = under
                    && let Some(delta) =
                        delta::encode(&read(&at.base)?, &content, content.len() / 2)
                {
                    let base = Some((at.base, base.depth.saturating_add(1)));
                    out.add(hash, e.size, e.mtime_ns, base, &delta)?;
                    return Ok(());
                }
                break;
            }
        }
        out.add(hash, e.size, e.mtime_ns, None, &content)?;
        Ok(())
    }
}

/// See [`BlobStore::series`].
pub struct Series<'a> {
    blobs: &'a BlobStore,
    writer: Option<Writer>,
    tmp: PathBuf,
    /// The blob added last, with the depth of its chain.
    last: Option<(Hash, u8, Vec<u8>)>,
    /// The blobs written here, with the depth of their chains.
    written: HashMap<Hash, u8>,
    /// Content bytes of them.
    held: u64,
}

impl Series<'_> {
    /// Whether a pack already holds `hash`; a loose copy does not count. Found, `gc` keeps it.
    fn packed(&self, hash: &Hash) -> bool {
        self.blobs.packed_contains(hash) && self.blobs.contains(hash)
    }

    /// Adds `bytes`, unless a pack already holds them.
    pub fn add(&mut self, bytes: Vec<u8>) -> Result<Hash> {
        let hash = Hash::of(&bytes);
        if self.written.contains_key(&hash) || self.packed(&hash) {
            self.last = None;
            return Ok(hash);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as i64);
        let delta = (self.last.as_ref())
            .filter(|(_, depth, _)| *depth < DEFAULT_MAX_DEPTH)
            .and_then(|(base, depth, before)| {
                let delta = delta::encode(before, &bytes, bytes.len() / 2)?;
                Some((*base, depth + 1, delta))
            });
        let Some(writer) = &mut self.writer else {
            return Err(JigError::internal("the pack is closed"));
        };
        let size = bytes.len() as u64;
        let depth = match &delta {
            Some((base, depth, delta)) => {
                writer.add(hash, size, now, Some((*base, *depth)), delta)?;
                *depth
            }
            None => {
                writer.add(hash, size, now, None, &bytes)?;
                0
            }
        };
        self.written.insert(hash, depth);
        self.held += size;
        self.last = Some((hash, depth, bytes));
        Ok(hash)
    }

    /// Adds `bytes` whole, under the hash the caller has just checked them against and that no
    /// pack holds: neither is looked at again, and no delta is tried.
    pub fn add_new(&mut self, hash: Hash, bytes: &[u8]) -> Result<()> {
        self.last = None;
        if self.written.contains_key(&hash) {
            return Ok(());
        }
        let Some(writer) = &mut self.writer else {
            return Err(JigError::internal("the pack is closed"));
        };
        let size = bytes.len() as u64;
        writer.add(hash, size, ns(SystemTime::now()), None, bytes)?;
        self.written.insert(hash, 0);
        self.held += size;
        Ok(())
    }

    /// The content bytes added so far.
    pub fn held(&self) -> u64 {
        self.held
    }

    /// Adds `content` as the record a client built for it, without compressing it again. The
    /// caller has checked that `record` rebuilds `content` and that `hash` is its hash. A delta
    /// whose base is not in this series, or whose chain would be too long, is encoded again here
    /// instead: a base outside the series could be dropped by a merge running meanwhile.
    pub fn add_record(&mut self, hash: Hash, record: Record, content: Vec<u8>) -> Result<()> {
        if self.written.contains_key(&hash) || self.packed(&hash) {
            self.last = None;
            return Ok(());
        }
        let size = content.len() as u64;
        if record.size != size {
            return Err(JigError::invalid(
                "a record does not have the length of its content",
            ));
        }
        let base = match record.base {
            None => None,
            Some(base) => match self.written.get(&base) {
                Some(&depth) if depth < DEFAULT_MAX_DEPTH => Some((base, depth + 1)),
                _ => return self.add(content).map(|_| ()),
            },
        };
        let Some(writer) = &mut self.writer else {
            return Err(JigError::internal("the pack is closed"));
        };
        let now = ns(SystemTime::now());
        writer.append(hash, size, now, base, record.zstd, &record.payload)?;
        let depth = base.map_or(0, |(_, d)| d);
        self.written.insert(hash, depth);
        self.held += size;
        self.last = Some((hash, depth, content));
        Ok(())
    }

    /// Makes what was added durable and readable. A series that becomes a pack then removes the
    /// loose copies of what it holds, so call it with the writers of the project held out (its
    /// gate), with [`crate::Store::mark_packs_allowed`] done; a tiny one is left loose.
    pub fn publish(self) -> Result<()> {
        self.publish_named().map(drop)
    }

    /// [`Series::publish`], naming the pack it became, if it did, for [`BlobStore::drop_pack`].
    pub fn publish_named(mut self) -> Result<Option<String>> {
        let Some((len, hash, entries)) = self.closed()? else {
            return Ok(None);
        };
        let blobs = self.blobs;
        let name = blobs.publish_pack(&self.tmp, len, hash, &entries, SERIES_CACHE, &|| {})?;
        blobs.use_pack(&name);
        // The index is durable and in use: the loose copies are redundant.
        for (h, _) in &entries {
            blobs.touched(h);
            match blobs.unlink_loose(&blobs.get_path(h)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(Some(name))
    }

    /// [`Series::publish`] for a pack made only with [`Series::add_new`] while a project is copied
    /// for the first time: its records are whole and were checked as they arrived, so they are not
    /// read back, and there is no loose copy to remove. What is lost or damaged can be asked for
    /// again.
    pub fn publish_new(mut self) -> Result<()> {
        let Some((len, hash, entries)) = self.closed()? else {
            return Ok(());
        };
        let blobs = self.blobs;
        let index = Index::from_bytes(encode_idx(len, &hash, &entries))?;
        Pack::open("new", self.tmp.clone(), index)?;
        let name = blobs.place_pack(&self.tmp, len, hash, &entries)?;
        blobs.use_pack(&name);
        for (h, _) in &entries {
            blobs.touched(h);
        }
        Ok(())
    }

    /// Flushes what was added to the unpublished pack. `None` when there is nothing to publish as
    /// a pack: nothing was added, or so little that it is left loose.
    fn closed(&mut self) -> Result<Option<Parts>> {
        let Some(writer) = self.writer.take() else {
            return Ok(None);
        };
        if self.written.is_empty() {
            return Ok(None);
        }
        let (len, hash, entries) = writer.finish()?;
        if self.written.len() < SERIES_MIN_BLOBS && self.held < SERIES_MIN_BYTES {
            self.blobs.unpack_series(&self.tmp, len, hash, &entries)?;
            return Ok(None);
        }
        // The ceiling is checked against what the pack takes, not what its contents weigh.
        if let Err(e) = self.blobs.reserve(len).map(drop) {
            let _ = fs::remove_file(&self.tmp);
            return Err(e);
        }
        Ok(Some((len, hash, entries)))
    }
}

impl Drop for Series<'_> {
    fn drop(&mut self) {
        // Gone once published; left behind otherwise.
        let _ = fs::remove_file(&self.tmp);
    }
}

/// What a repack should do.
pub struct RepackOptions<'a> {
    /// Loose blobs younger than this stay loose.
    pub grace: Duration,
    /// Longest chain of deltas (see [`DEFAULT_MAX_DEPTH`]).
    pub max_depth: u8,
    /// Whether anything still refers to a blob; blobs already in a pack that nothing refers to are
    /// dropped (unless another blob needs them as a base).
    pub is_live: &'a (dyn Fn(&Hash) -> bool + Sync),
    /// Blobs whose loose file stays: not packed, and not removed when a pack also holds them.
    pub keep_loose: &'a (dyn Fn(&Hash) -> bool + Sync),
    /// Preferred base of a blob: its previous version at the same path.
    pub hints: &'a HashMap<Hash, Hash>,
    /// Do all the work except publishing anything.
    pub dry_run: bool,
    /// The most bytes of loose blobs one pack takes (oldest first, at least one); the rest wait.
    pub max_loose_bytes: Option<u64>,
    /// Write a pack of the new blobs only and leave the old packs as they are: the temporary space is
    /// the size of the new pack, not of the whole store.
    pub keep_old_packs: bool,
    /// Memory for reconstructed contents while deltas are made and checked.
    pub cache_bytes: usize,
    /// Called between one blob and the next while the pack is written and checked: it may take its
    /// time, to leave the machine to others.
    pub pause: &'a dyn Fn(),
}

/// A new pack that is written, checked and durable, but not yet in use: nothing has been removed.
#[derive(Debug, Default)]
pub struct PreparedRepack {
    pub report: RepackReport,
    /// Contents of the old packs the new one leaves out.
    pub dropped: Vec<Hash>,
    /// The new pack, when one was written.
    name: Option<String>,
    old: Vec<(String, PathBuf)>,
    keep_old: bool,
    /// Loose copies that are no longer needed once the new pack is in use.
    loose: Vec<PathBuf>,
    /// The packs as they will be after the swap, with whether they include the old ones.
    loaded: Option<(bool, PackSet)>,
    /// Old packs out of use, for [`BlobStore::repack_retire`] to delete.
    retire: Vec<(String, PathBuf)>,
}

/// What a repack did.
#[derive(Debug, Default, Clone, Serialize)]
pub struct RepackReport {
    pub dry_run: bool,
    /// Nothing to do: no old loose blobs and nothing to drop.
    pub nothing_to_do: bool,
    pub loose_packed: u64,
    pub loose_bytes: u64,
    /// Loose blobs left for a later pass by `max_loose_bytes`.
    pub loose_deferred: u64,
    pub carried: u64,
    pub dropped_unreferenced: u64,
    pub skipped_corrupt: u64,
    pub objects: u64,
    pub deltas: u64,
    pub fulls: u64,
    pub max_depth_seen: u64,
    /// Content bytes of every blob in the pack (what they take loose).
    pub content_bytes: u64,
    pub pack_bytes: u64,
    pub old_packs_removed: u64,
    pub loose_removed: u64,
    pub pack: String,
    pub ms: u64,
}

/// What a check of the stored contents found.
#[derive(Debug, Default, Clone, Serialize)]
pub struct PackCheck {
    /// Loose files read (contents and records).
    pub loose: u64,
    pub packs: u64,
    pub objects: u64,
    pub bytes: u64,
    pub problems: Vec<String>,
}

impl PackCheck {
    fn check_records(
        &mut self,
        source: &Source<'_>,
        records: &[(Hash, Option<Hash>)],
        packed: bool,
    ) {
        let checked = source.check_all(records, packed, |hash, found| {
            if let Err(e) = found {
                self.problems.push(format!("{hash}: {}", e.message));
            }
            Ok(())
        });
        if let Err(e) = checked {
            self.problems.push(e.message);
        }
    }
}

/// Counts for `gc`.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct PackStats {
    pub packs: u64,
    pub objects: u64,
    pub content_bytes: u64,
    pub pack_bytes: u64,
}

struct Local {
    map: HashMap<Hash, Arc<Vec<u8>>>,
    order: VecDeque<Hash>,
    bytes: usize,
}

impl Local {
    const CAP: usize = 256 << 20;
    fn insert_within(&mut self, cap: usize, h: Hash, d: Arc<Vec<u8>>) {
        if cap >= Self::CAP {
            self.insert(h, d);
            return;
        }
        if d.len() > cap / 2 {
            return;
        }
        while self.bytes + d.len() > cap {
            let Some(o) = self.order.pop_front() else {
                break;
            };
            if let Some(x) = self.map.remove(&o) {
                self.bytes -= x.len();
            }
        }
        self.insert(h, d);
    }
    fn insert(&mut self, h: Hash, d: Arc<Vec<u8>>) {
        if d.len() > Self::CAP / 2 {
            return;
        }
        while self.bytes + d.len() > Self::CAP {
            let Some(o) = self.order.pop_front() else {
                break;
            };
            if let Some(x) = self.map.remove(&o) {
                self.bytes -= x.len();
            }
        }
        self.bytes += d.len();
        self.order.push_back(h);
        self.map.insert(h, d);
    }
}

fn ns(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i64,
        Err(e) => -(e.duration().as_nanos() as i64),
    }
}

/// What is known of `blobs/.cat/`.
#[derive(Debug)]
pub(crate) struct Copies {
    ceiling: u64,
    kept: Duration,
    /// Bytes written since the last sweep.
    written: u64,
    swept: bool,
    /// When [`trim_copies`] has to look again: set while copies may be over the ceiling.
    due: Option<Instant>,
}

/// The `.cat` directories with a `due` of their own.
static DUE: Mutex<Vec<(PathBuf, Arc<Mutex<Copies>>)>> = Mutex::new(Vec::new());

/// Sweeps the copies whose time has come. A burst leaves them all too young to go, and nothing may
/// ever write another: whoever lets go of idle caches calls this. It touches no disk before then.
pub(crate) fn trim_copies() {
    let mut due = DUE.lock().unwrap_or_else(|e| e.into_inner());
    due.retain(|(dir, copies)| {
        let mut copies = copies.lock().unwrap_or_else(|e| e.into_inner());
        if copies.due.is_some_and(|at| at <= Instant::now()) {
            let wait = sweep_copies(dir, Path::new(""), copies.ceiling, copies.kept);
            copies.due = wait.map(|wait| Instant::now() + wait);
        }
        copies.due.is_some()
    });
}

impl Default for Copies {
    fn default() -> Copies {
        Copies {
            ceiling: 128 << 20,
            kept: Duration::from_secs(600),
            written: 0,
            swept: false,
            due: None,
        }
    }
}

/// Removes the oldest copies of `dir` until they take `ceiling` bytes, except `handed` and those
/// younger than `kept`. When it stays over because of those, how long until the oldest can go.
fn sweep_copies(dir: &Path, handed: &Path, ceiling: u64, kept: Duration) -> Option<Duration> {
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut held: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    held.sort();
    let mut total: u64 = held.iter().map(|(_, len, _)| len).sum();
    for (at, len, path) in held {
        if total <= ceiling {
            break;
        }
        if let Ok(age) = at.elapsed()
            && age < kept
        {
            return Some(kept - age);
        }
        if path != handed && fs::remove_file(&path).is_ok() {
            total -= len;
        }
    }
    None
}

/// Copies the `size` bytes of `src` into the new file `dest`, which is removed on failure. The length
/// is known, so no call is spent looking for the end.
#[cfg(test)]
pub(crate) static GOING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Between the look at a loose file and its use: where a test takes away those of [`GOING`], as a
/// collection may.
pub(crate) fn looked(_path: &Path) {
    #[cfg(test)]
    {
        let mut going = locked(&GOING);
        if let Some(at) = going.iter().position(|p| p == _path) {
            going.remove(at);
            fs::remove_file(_path).unwrap();
        }
    }
}

#[cfg(test)]
thread_local! {
    /// What this thread made durable of a pack and what it removed, in order: a test cannot cut
    /// the power.
    pub(crate) static STEPS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn step(_name: &'static str) {
    #[cfg(test)]
    STEPS.with_borrow_mut(|steps| steps.push(_name));
}

/// The files of the directories already listed.
#[derive(Default)]
pub(crate) struct Listed {
    dirs: std::cell::RefCell<HashMap<PathBuf, HashSet<std::ffi::OsString>>>,
}

impl Listed {
    fn holds(&self, path: &Path) -> bool {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let mut dirs = self.dirs.borrow_mut();
        if let Some(names) = dirs.get(dir) {
            return names.contains(name);
        }
        let names: HashSet<std::ffi::OsString> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.file_name())
            .collect();
        let found = names.contains(name);
        dirs.insert(dir.to_path_buf(), names);
        found
    }

    /// How many directories were listed (tests).
    #[cfg(test)]
    pub(crate) fn listings(&self) -> usize {
        self.dirs.borrow().len()
    }
}

/// Whether there is no file at `path` any more.
pub(crate) fn is_gone(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn copy_bytes(src: &Path, dest: &Path, size: u64) -> std::io::Result<()> {
    let mut input = std::io::Read::take(File::open(src)?, size);
    let mut out = OpenOptions::new().write(true).create_new(true).open(dest)?;
    if let Err(e) = std::io::copy(&mut input, &mut out) {
        drop(out);
        let _ = fs::remove_file(dest);
        return Err(e);
    }
    jig_fs::count_copied();
    Ok(())
}

impl BlobStore {
    pub(crate) fn packs_dir(&self) -> PathBuf {
        self.root.join("packs")
    }

    pub(crate) fn packs_snapshot(&self) -> Arc<PackSet> {
        self.packs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What `look` finds with the packs in use, asked again if they changed meanwhile: a loose file
    /// that was not there any more went to a pack `look` did not have.
    pub(crate) fn with_packs<T>(
        &self,
        look: impl Fn(&PackSet) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut set = self.packs_snapshot();
        loop {
            let found = look(&set);
            if matches!(found, Ok(Some(_))) {
                return found;
            }
            let now = self.packs_snapshot();
            if Arc::ptr_eq(&set, &now) {
                return found;
            }
            set = now;
        }
    }

    pub(crate) fn read_packed(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        // A manifest record, loose or packed, reads as the JSON it keeps.
        if let Some((_, bytes)) = self.rebuild_manifest(hash)? {
            return Ok(Some(bytes));
        }
        let set = self.packs_snapshot();
        if set.is_empty() {
            return Ok(None);
        }
        read_in(&set, self.cache, hash)
    }

    /// Up to `len` bytes of the blob from `off` (loose or packed), cheaply: a packed blob is not rebuilt.
    /// `NotFound` if absent.
    pub fn read_range(&self, hash: &Hash, off: u64, len: usize) -> Result<Vec<u8>> {
        match File::open(self.get_path(hash)) {
            Ok(f) => {
                let mut chunk = vec![0u8; len];
                let mut got = 0;
                while got < len {
                    let n = f.read_at(&mut chunk[got..], off + got as u64)?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                chunk.truncate(got);
                Ok(chunk)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some((_, bytes)) = self.rebuild_manifest(hash)? {
                    let from = bytes.len().min(off as usize);
                    let to = bytes.len().min(from.saturating_add(len));
                    return Ok(bytes[from..to].to_vec());
                }
                let set = self.packs_snapshot();
                // A content just rebuilt is still at hand, and its chain is not walked again.
                if let Some(data) = held(self.cache, set.id, hash) {
                    let from = data.len().min(off as usize);
                    let to = data.len().min(from.saturating_add(len));
                    return Ok(data[from..to].to_vec());
                }
                read_range_in(&set, hash, off, len)?
                    .ok_or_else(|| JigError::not_found(format!("blob {hash} does not exist")))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Content length of a blob that is in a pack.
    pub(crate) fn packed_size(&self, hash: &Hash) -> Option<u64> {
        let size = |set: &PackSet| {
            let packed = set.find(hash).ok().flatten().map(|(_, e)| e.size);
            Ok(packed.or_else(|| loose_header(&self.root, hash).map(|h| h.size)))
        };
        self.with_packs(size).ok().flatten()
    }

    pub(crate) fn packed_mtime(&self, hash: &Hash) -> Option<i64> {
        let set = self.packs_snapshot();
        set.find(hash).ok().flatten().map(|(_, e)| e.mtime_ns)
    }

    /// Whether the manifest a log record names is stored. With `look` it is [`BlobStore::contains`];
    /// without it, a loose record is taken as there when its file is, unopened (it is read, and
    /// checked, when somebody asks for that manifest).
    pub(crate) fn logged(&self, hash: &Hash, look: bool) -> bool {
        if look {
            return self.contains(hash);
        }
        // The packs in memory before the disk.
        if matches!(self.packs_snapshot().find(hash), Ok(Some(_))) {
            return true;
        }
        let record = crate::manifests::record_path(&self.root, hash);
        let there = |set: &PackSet| {
            let found = matches!(set.find(hash), Ok(Some(_)))
                || fs::symlink_metadata(&record).is_ok_and(|m| m.is_file() && m.len() > 0);
            Ok(found.then_some(()))
        };
        fs::symlink_metadata(self.get_path(hash)).is_ok()
            || matches!(self.with_packs(there), Ok(Some(())))
    }

    /// [`BlobStore::logged`] for one record after another: a directory of loose files is listed once
    /// for all of them, instead of a look at the disk for each. What the listing does not show is
    /// asked again one by one, so what counts as missing is the same.
    pub(crate) fn logged_listed(&self, hash: &Hash, look: bool, listed: &Listed) -> bool {
        if look {
            return self.contains(hash);
        }
        matches!(self.packs_snapshot().find(hash), Ok(Some(_)))
            || listed.holds(&self.get_path(hash))
            || listed.holds(&crate::manifests::record_path(&self.root, hash))
            || self.logged(hash, false)
    }

    pub(crate) fn packed_contains(&self, hash: &Hash) -> bool {
        self.packed_size(hash).is_some()
    }

    /// Packs that could not be loaded when the store was opened (damaged index or file).
    pub fn pack_problems(&self) -> Vec<String> {
        self.packs_snapshot().problems.clone()
    }

    /// Counts of the packs.
    pub fn pack_stats(&self) -> PackStats {
        let set = self.packs_snapshot();
        PackStats {
            packs: set.packs.len() as u64,
            objects: set.totals().0,
            content_bytes: set.totals().1,
            pack_bytes: set.pack_bytes(),
        }
    }

    /// Removes what a crashed repack left: temporary files and packs without a valid index.
    pub(crate) fn clean_packs(&self) {
        let dir = self.packs_dir();
        let Ok(rd) = fs::read_dir(&dir) else {
            return;
        };
        let _ = fs::remove_dir_all(self.root.join(".cat"));
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let orphan = name.strip_suffix(".pack").is_some_and(|stem| {
                let idx = dir.join(format!("{stem}.idx"));
                !idx.is_file()
            });
            if name.ends_with(".tmp") || name.starts_with('.') || orphan {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    /// [`BlobStore::verify_packs`] and every loose file too: a power cut can leave one of the right
    /// length full of zeros, which only its hash tells. A damaged loose copy of a packed blob is a
    /// cache and is removed.
    pub fn verify_all(&self) -> PackCheck {
        let mut r = self.verify_packs();
        for (hash, _, size, _) in self.list_loose(Duration::ZERO, &|| {}) {
            r.loose += 1;
            r.bytes += size;
            if let Err(e) = self.sound_loose(&hash) {
                r.problems.push(format!("{hash}: {}", e.message));
            }
        }
        let set = self.packs_snapshot();
        let cache = Mutex::new(Cache::new(CACHE_BYTES));
        let source = Source {
            root: &self.root,
            sets: &[&set],
            cache: &cache,
        };
        let mut records = Vec::new();
        for (hash, _, size, _) in self.list_records(Duration::ZERO) {
            r.loose += 1;
            r.bytes += size;
            let base = loose_header(&self.root, &hash).and_then(|h| h.base);
            records.push((hash, base));
        }
        r.check_records(&source, &records, false);
        r
    }

    /// Checks every pack: the hash of the file, and every blob in it rebuilt and compared with its hash.
    pub fn verify_packs(&self) -> PackCheck {
        let set = self.packs_snapshot();
        let mut r = PackCheck {
            problems: set.problems.clone(),
            ..PackCheck::default()
        };
        let cache = Mutex::new(Cache::new(CACHE_BYTES));
        for pack in &set.packs {
            r.packs += 1;
            let mut hasher = blake3::Hasher::new();
            match File::open(&pack.path).and_then(|f| hasher.update_reader(f).map(|_| ())) {
                Ok(()) if Hash(*hasher.finalize().as_bytes()) == pack.pack_hash => {}
                Ok(()) => r
                    .problems
                    .push(format!("{}: the file does not match its index", pack.name)),
                Err(e) => r.problems.push(format!("{}: {e}", pack.name)),
            }
        }
        let source = Source {
            root: &self.root,
            sets: &[&set],
            cache: &cache,
        };
        let mut records = Vec::new();
        for (pi, pack) in set.packs.iter().enumerate() {
            let held = set.in_file_order(pi).unwrap_or_else(|e| {
                r.problems.push(format!("{}: {}", pack.name, e.message));
                Vec::new()
            });
            for (h, e) in &held {
                r.objects += 1;
                r.bytes += e.size;
                let read = match pack.manifest_base(e) {
                    Ok(Some(base)) => {
                        records.push((*h, base));
                        Ok(())
                    }
                    Ok(None) => read_in(&set, &cache, h).map(|_| ()),
                    Err(err) => Err(err),
                };
                if let Err(err) = read {
                    r.problems.push(format!("{h}: {}", err.message));
                }
            }
        }
        r.check_records(&source, &records, true);
        r
    }

    /// Writes blob `hash` to `dest` (a new file) and returns the modification time of the stored blob.
    /// A loose blob is cloned. A packed one is rebuilt and checked; where `dest` can share blocks with
    /// the store it gets a loose copy first, a cache the next folder clones too.
    pub fn copy_to(&self, hash: &Hash, dest: &Path) -> Result<i64> {
        self.copy_blob(hash, dest, true)
    }

    /// Like [`BlobStore::copy_to`] for a caller that sets the mode and the times of `dest` itself:
    /// where nothing can be shared, only the bytes are moved.
    pub fn copy_content_to(&self, hash: &Hash, dest: &Path) -> Result<i64> {
        self.copy_blob(hash, dest, false)
    }

    fn copy_blob(&self, hash: &Hash, dest: &Path, stamped: bool) -> Result<i64> {
        let loose = self.get_path(hash);
        // One `lstat` tells both that there is a loose file and its time; `sound_loose` is asked
        // only when the file is there and not whole.
        let held = match jig_fs::lstat(&loose) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Ok(st) if self.check_loose(hash).is_ok() => Some(st),
            _ if self.sound_loose(hash)? => jig_fs::lstat(&loose).ok(),
            _ => None,
        };
        looked(&loose);
        if let Some(st) = held {
            // Linux only: elsewhere one `clonefile` (or the system's copy) does it all.
            let bytes_only = cfg!(target_os = "linux")
                && !stamped
                && st.kind == jig_fs::FileKind::File
                && !dest.parent().is_some_and(|dir| self.reflinks_into(dir));
            let done = match bytes_only {
                true => copy_bytes(&loose, dest, st.size),
                false => jig_fs::clone_or_copy_file(&loose, dest).map(drop),
            };
            match done {
                Ok(()) => return Ok(st.mtime_ns),
                // Packed and taken away since it was looked at: it is read from its pack.
                Err(_) if is_gone(&loose) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let Some(bytes) = self.read_packed(hash)? else {
            return Err(JigError::not_found(format!("blob {hash} does not exist")));
        };
        let mtime = self.packed_mtime(hash).unwrap_or(0);
        let shares = dest.parent().is_some_and(|dir| self.reflinks_into(dir));
        // A cache that cannot be written (a full disk) does not keep the file from being written.
        if shares && self.cache_loose(hash, &bytes, mtime).is_ok() {
            looked(&loose);
            match jig_fs::clone_or_copy_file(&loose, dest) {
                Ok(_) => return Ok(mtime),
                Err(_) if is_gone(&loose) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(dest)?;
        f.write_all(&bytes)?;
        jig_fs::count_copied();
        Ok(mtime)
    }

    /// The file of the blob, when it is loose and whole: what reads it needs no copy.
    pub fn loose_path(&self, hash: &Hash) -> Result<Option<PathBuf>> {
        Ok(self.sound_loose(hash)?.then(|| self.get_path(hash)))
    }

    /// A path from which the blob can be read as a file: its own when loose, else a copy rebuilt in
    /// `blobs/.cat/`. The copies are a cache: past a ceiling the oldest go, never one handed out in
    /// the last minutes.
    pub fn readable_path(&self, hash: &Hash) -> Result<PathBuf> {
        let loose = self.get_path(hash);
        if self.sound_loose(hash)? {
            return Ok(loose);
        }
        let Some(bytes) = self.read_packed(hash)? else {
            return Ok(loose);
        };
        let dir = self.root.join(".cat");
        fs::create_dir_all(&dir)?;
        let path = dir.join(hash.to_hex());
        let mut copies = self.copies.lock().unwrap_or_else(|e| e.into_inner());
        // Compared, not trusted: the copy is not flushed to disk when written.
        if fs::read(&path).is_ok_and(|held| held == bytes) {
            // Handed out again: as good as new for the sweep.
            if let Ok(f) = fs::File::open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
            return Ok(path);
        }
        let _ = fs::remove_file(&path);
        let tmp = dir.join(format!(
            ".{}.{}",
            hash.to_hex(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        drop(f);
        jig_fs::rename(&tmp, &path)?;
        let first_owed = copies.due.is_none();
        if first_owed {
            copies.due = Some(Instant::now() + copies.kept);
        }
        copies.written += bytes.len() as u64;
        // The first one of a process looks at what earlier ones left.
        if copies.written >= copies.ceiling / 4 || !copies.swept {
            sweep_copies(&dir, &path, copies.ceiling, copies.kept);
            copies.written = 0;
            copies.swept = true;
        }
        // Not held while taking `DUE`, which `trim_copies` holds while taking this one.
        drop(copies);
        if first_owed {
            let mut due = DUE.lock().unwrap_or_else(|e| e.into_inner());
            due.push((dir, Arc::clone(&self.copies)));
        }
        Ok(path)
    }

    /// The ceiling of the copies of [`BlobStore::readable_path`] and how long one handed out stays.
    #[doc(hidden)]
    pub fn set_copies_limit(&self, ceiling: u64, kept: Duration) {
        let mut copies = self.copies.lock().unwrap_or_else(|e| e.into_inner());
        (copies.ceiling, copies.kept) = (ceiling, kept);
    }

    /// The loose files written at least `grace` ago: hash, path, length and time. `pause` is called
    /// all along.
    pub(crate) fn list_loose(
        &self,
        grace: Duration,
        pause: &dyn Fn(),
    ) -> Vec<(Hash, PathBuf, u64, i64)> {
        list_loose_in(&self.root, grace, pause)
    }
}

/// [`BlobStore::list_loose`] of the store at `root`.
pub(crate) fn list_loose_in(
    root: &Path,
    grace: Duration,
    pause: &dyn Fn(),
) -> Vec<(Hash, PathBuf, u64, i64)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    let now = SystemTime::now();
    for shard in rd.flatten() {
        pause();
        let Some(prefix) = shard.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if prefix.len() != 2 || !shard.path().is_dir() {
            continue;
        }
        for blob in fs::read_dir(shard.path()).into_iter().flatten().flatten() {
            let Some(rest) = blob.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(hash) = Hash::from_hex(&format!("{prefix}{rest}")) else {
                continue;
            };
            let Ok(md) = blob.metadata() else { continue };
            if !md.is_file() {
                continue;
            }
            let Ok(modified) = md.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or_default() < grace {
                continue;
            }
            out.push((hash, blob.path(), md.len(), ns(modified)));
        }
    }
    out
}

impl BlobStore {
    /// Moves old loose blobs into one pack, storing versions of the same file as deltas.
    ///
    /// The old packs are merged into the new one (their deltas stay deltas), blobs nothing
    /// refers to are dropped, and the loose copies and the old packs are deleted only after the new
    /// pack is durable and every blob in it has been read back and checked. The caller must keep
    /// operations that create references out meanwhile (the project's gate) and must have run
    /// [`BlobStore::sync`]-compatible writers only: blobs younger than `grace` are never touched.
    pub fn repack(&self, o: &RepackOptions<'_>) -> Result<RepackReport> {
        let started = Instant::now();
        let mut prepared = self.repack_prepare(o)?;
        if !o.dry_run {
            self.repack_swap(&mut prepared, false)?;
            self.repack_remove(&mut prepared, usize::MAX);
            self.repack_retire(&mut prepared);
        }
        prepared.report.ms = started.elapsed().as_millis() as u64;
        Ok(prepared.report)
    }

    /// The slow half of a repack, safe to run while others read and write: writes the new pack,
    /// checks every blob in it and makes it durable. Nothing is removed and nothing changes for
    /// readers until [`BlobStore::repack_swap`].
    pub fn repack_prepare(&self, o: &RepackOptions<'_>) -> Result<PreparedRepack> {
        let started = Instant::now();
        self.sync()?;
        let old = self.packs_snapshot();
        let mut rep = RepackReport {
            dry_run: o.dry_run,
            ..RepackReport::default()
        };

        // 1. What is loose.
        let mut loose: HashMap<Hash, (PathBuf, u64, i64)> = HashMap::new();
        let mut loose_dups: Vec<(Hash, PathBuf)> = Vec::new();
        for (h, path, size, mtime) in self.list_loose(o.grace, o.pause) {
            (o.pause)();
            if (o.keep_loose)(&h) {
                continue;
            }
            if old.find(&h)?.is_some() {
                loose_dups.push((h, path));
            } else if (o.is_live)(&h) {
                loose.insert(h, (path, size, mtime));
            }
        }

        // Manifest records are packed as they are.
        let mut records: HashSet<Hash> = HashSet::new();
        for (h, path, size, mtime) in self.list_records_pausing(o.grace, o.pause) {
            (o.pause)();
            if old.find(&h)?.is_some() {
                loose_dups.push((h, path));
            } else if (o.is_live)(&h) && !loose.contains_key(&h) {
                loose.insert(h, (path, size, mtime));
                records.insert(h);
            }
        }

        // The batch: the oldest first, so that a previous version is packed before the next one.
        if let Some(limit) = o.max_loose_bytes {
            let mut by_age: Vec<(i64, Hash, u64)> = loose
                .iter()
                .map(|(h, (_, size, t))| (*t, *h, *size))
                .collect();
            by_age.sort();
            let mut taken = 0u64;
            for (i, (_, h, size)) in by_age.into_iter().enumerate() {
                if i > 0 && taken.saturating_add(size) > limit {
                    loose.remove(&h);
                    rep.loose_deferred += 1;
                } else {
                    taken = taken.saturating_add(size);
                }
            }
        }

        // 2. What of the old packs stays: what is referenced, and the bases those need.
        let mut keep: HashSet<Hash> = HashSet::new();
        if !o.keep_old_packs {
            for found in old.walk() {
                let (h, ..) = found?;
                (o.pause)();
                if (o.is_live)(&h) {
                    keep.insert(h);
                }
            }
        }
        let mut stack: Vec<Hash> = keep.iter().copied().collect();
        while let Some(h) = stack.pop() {
            let Some((_, e)) = old.find(&h)? else {
                continue;
            };
            if e.depth > 0 {
                if old.find(&e.base)?.is_none() {
                    return Err(JigError::corrupt(format!(
                        "blob {h} is a delta against {}, which is not stored",
                        e.base
                    )));
                }
                if keep.insert(e.base) {
                    stack.push(e.base);
                }
            }
        }
        let mut dropped: Vec<Hash> = Vec::new();
        if !o.keep_old_packs {
            for found in old.walk() {
                let (h, ..) = found?;
                (o.pause)();
                if !keep.contains(&h) {
                    dropped.push(h);
                }
            }
        }
        rep.dropped_unreferenced = dropped.len() as u64;
        // Loose copies of blobs a pack that stays already holds.
        let dups: Vec<(Hash, PathBuf)> = loose_dups
            .into_iter()
            .filter(|(h, _)| o.keep_old_packs || keep.contains(h))
            .collect();
        // A single pack of the old format is still work for a merge: its records get compressed.
        let nothing_new = loose.is_empty()
            && (o.keep_old_packs
                || (rep.dropped_unreferenced == 0
                    && old.packs.len() <= 1
                    && old.packs.iter().all(|p| !p.v1)));
        if nothing_new {
            rep.nothing_to_do = dups.is_empty();
            let dups = self.readable_in(&old, dups, o.pause);
            rep.ms = started.elapsed().as_millis() as u64;
            return Ok(PreparedRepack {
                report: rep,
                loose: dups,
                ..PreparedRepack::default()
            });
        }

        // 3. Write the new pack to a temporary name.
        let packs_dir = self.packs_dir();
        fs::create_dir_all(&packs_dir)?;
        let tmp_pack = packs_dir.join(format!(
            "{}-{}.pack.tmp",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let mut w = Writer::create((!o.dry_run).then_some(tmp_pack.as_path()))?;
        let built = self.write_pack(o, &old, &keep, &loose, &records, &mut w, &mut rep);
        let finished = built.and_then(|packed| w.finish().map(|f| (packed, f)));
        let (packed_loose, (pack_len, pack_hash, entries)) = match finished {
            Ok(x) => x,
            Err(e) => {
                let _ = fs::remove_file(&tmp_pack);
                return Err(e);
            }
        };
        rep.objects = entries.len() as u64;
        rep.pack_bytes = pack_len;
        rep.content_bytes = entries.iter().map(|(_, e)| e.size).sum();
        rep.deltas = entries.iter().filter(|(_, e)| e.depth > 0).count() as u64;
        rep.fulls = rep.objects - rep.deltas;
        rep.max_depth_seen = entries
            .iter()
            .map(|(_, e)| u64::from(e.depth))
            .max()
            .unwrap_or(0);
        let name = pack_hash.to_hex()[..16].to_string();
        rep.pack.clone_from(&name);
        if o.dry_run {
            rep.ms = started.elapsed().as_millis() as u64;
            return Ok(PreparedRepack {
                report: rep,
                dropped,
                ..PreparedRepack::default()
            });
        }

        // 4 and 5. Checked, then published.
        self.publish_pack(
            &tmp_pack,
            pack_len,
            pack_hash,
            &entries,
            o.cache_bytes,
            o.pause,
        )?;
        rep.ms = started.elapsed().as_millis() as u64;
        let mut remove = packed_loose;
        // Those of a merge are in the new pack, which was just read.
        remove.extend(match o.keep_old_packs {
            true => self.readable_in(&old, dups, o.pause),
            false => dups.into_iter().map(|(_, path)| path).collect(),
        });
        Ok(PreparedRepack {
            report: rep,
            dropped,
            name: Some(name),
            old: old
                .packs
                .iter()
                .map(|p| (p.name.clone(), p.path.clone()))
                .collect(),
            keep_old: o.keep_old_packs,
            loose: remove,
            loaded: None,
            retire: Vec::new(),
        })
    }

    /// The files of those of `dups`, loose copies of what `packs` hold, whose packed copy reads
    /// right: another loose one may be the only good copy, and stays.
    fn readable_in(
        &self,
        packs: &PackSet,
        dups: Vec<(Hash, PathBuf)>,
        pause: &dyn Fn(),
    ) -> Vec<PathBuf> {
        let cache = Mutex::new(Cache::new(SERIES_CACHE));
        let source = Source {
            root: &self.root,
            sets: &[packs],
            cache: &cache,
        };
        let mut good: HashSet<Hash> = HashSet::new();
        let mut records = Vec::new();
        for (hash, _) in &dups {
            pause();
            let Ok(Some((pi, entry))) = packs.find(hash) else {
                continue;
            };
            match packs.packs[pi].manifest_base(&entry) {
                Ok(Some(base)) => records.push((*hash, base)),
                Ok(None) if matches!(read_in(packs, &cache, hash), Ok(Some(_))) => {
                    good.insert(*hash);
                }
                _ => {}
            }
        }
        let checked = source.check_all(&records, true, |hash, found| {
            pause();
            if found.is_ok() {
                good.insert(*hash);
            }
            Ok(())
        });
        // It only ends early with an error of its caller, who has none.
        debug_assert!(checked.is_ok());
        let kept = dups.into_iter().filter(|(hash, _)| good.contains(hash));
        kept.map(|(_, path)| path).collect()
    }

    /// Reads every blob of the pack written at `tmp_pack` back and gives it its name: the pack,
    /// the directory flushed, then the index (the commit point).
    fn publish_pack(
        &self,
        tmp_pack: &Path,
        pack_len: u64,
        pack_hash: Hash,
        entries: &[(Hash, Entry)],
        cache_bytes: usize,
        pause: &dyn Fn(),
    ) -> Result<String> {
        let name = pack_hash.to_hex()[..16].to_string();
        let verified = (|| -> Result<()> {
            let mut set = PackSet {
                root: self.root.clone(),
                ..PackSet::default()
            };
            let index = Index::from_bytes(encode_idx(pack_len, &pack_hash, entries))?;
            set.packs
                .push(Pack::open(&name, tmp_pack.to_path_buf(), index)?);
            let cache = Mutex::new(Cache::new(cache_bytes.min(CACHE_BYTES)));
            let old = self.packs_snapshot();
            let mut records = Vec::new();
            let mut order: Vec<&(Hash, Entry)> = entries.iter().collect();
            order.sort_by_key(|(_, e)| e.offset);
            for (h, e) in order {
                pause();
                if let Some(base) = set.packs[0].manifest_base(e)? {
                    records.push((*h, base));
                    continue;
                }
                read_in(&set, &cache, h)?
                    .ok_or_else(|| JigError::internal("a blob of the new pack is missing"))?;
            }
            // A base may be in a pack that goes away only after this check.
            let source = Source {
                root: &self.root,
                sets: &[&set, &old],
                cache: &cache,
            };
            source.check_all(&records, true, |_, found| {
                pause();
                found
            })
        })();
        if let Err(e) = verified {
            let _ = fs::remove_file(tmp_pack);
            return Err(JigError::corrupt(format!(
                "repack aborted, nothing was changed: the new pack failed its check ({})",
                e.message
            )));
        }
        self.place_pack(tmp_pack, pack_len, pack_hash, entries)
    }

    /// Gives the whole pack at `tmp_pack` its name and then its index: with no index it does not
    /// count, and is removed when the store is next opened.
    fn place_pack(
        &self,
        tmp_pack: &Path,
        pack_len: u64,
        pack_hash: Hash,
        entries: &[(Hash, Entry)],
    ) -> Result<String> {
        let packs_dir = self.packs_dir();
        let name = pack_hash.to_hex()[..16].to_string();
        jig_fs::rename(tmp_pack, packs_dir.join(format!("{name}.pack")))?;
        jig_fs::sync_dir(&packs_dir)?;
        // The folder itself may be new: without its own entry, a power cut would take it whole.
        jig_fs::sync_dir(&self.root)?;
        step("name");
        jig_fs::write_atomic(
            &packs_dir.join(format!("{name}.idx")),
            &encode_idx(pack_len, &pack_hash, entries),
            jig_fs::WriteOptions {
                mode: 0o444,
                durable: true,
            },
        )?;
        step("index");
        Ok(name)
    }

    /// Puts the pack just published among the ones in use.
    fn use_pack(&self, name: &str) {
        let mut in_use = self.packs.write().unwrap_or_else(|e| e.into_inner());
        let mut names: Vec<String> = in_use.packs.iter().map(|p| p.name.clone()).collect();
        names.push(name.to_string());
        *in_use = Arc::new(PackSet::load(&self.packs_dir(), Some(&names)));
    }

    /// Writes the blobs of the unpublished pack at `tmp_pack` as loose ones, durably.
    fn unpack_series(
        &self,
        tmp_pack: &Path,
        pack_len: u64,
        pack_hash: Hash,
        entries: &[(Hash, Entry)],
    ) -> Result<()> {
        let mut set = PackSet::default();
        let index = Index::from_bytes(encode_idx(pack_len, &pack_hash, entries))?;
        set.packs
            .push(Pack::open("series", tmp_pack.to_path_buf(), index)?);
        let cache = Mutex::new(Cache::new(SERIES_CACHE));
        for (h, _) in entries {
            let bytes = read_in(&set, &cache, h)?
                .ok_or_else(|| JigError::internal("a blob of the series is missing"))?;
            self.put_metadata(&bytes)?;
        }
        self.sync()
    }

    /// A pack written one blob at a time, each a delta against the one before when that is
    /// smaller. Nothing is in use until [`Series::publish`].
    pub fn series(&self) -> Result<Series<'_>> {
        let packs_dir = self.packs_dir();
        fs::create_dir_all(&packs_dir)?;
        let tmp = packs_dir.join(format!(
            "{}-{}.pack.tmp",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let writer = Writer::create(Some(&tmp))?;
        Ok(Series {
            blobs: self,
            writer: Some(writer),
            tmp,
            last: None,
            written: HashMap::new(),
            held: 0,
        })
    }

    /// Reads the indexes [`BlobStore::repack_swap`] will put in use, which grow with the store:
    /// call it while writers run, so that they are held out only for the swap itself.
    pub fn repack_load(&self, p: &mut PreparedRepack) {
        if let Some(name) = &p.name {
            p.loaded = Some((p.keep_old, self.load_new(name, p.keep_old, &p.old)));
        }
    }

    fn load_new(&self, name: &str, keep_old: bool, old: &[(String, PathBuf)]) -> PackSet {
        let mut names = vec![name.to_string()];
        if keep_old {
            names.extend(old.iter().map(|(n, _)| n.clone()));
        }
        PackSet::load(&self.packs_dir(), Some(&names))
    }

    /// Deletes the packs a swap put out of use. Nobody need be held out.
    pub fn repack_retire(&self, p: &mut PreparedRepack) {
        if p.retire.is_empty() {
            return;
        }
        let packs_dir = self.packs_dir();
        for (old, path) in p.retire.drain(..) {
            let _ = fs::remove_file(packs_dir.join(format!("{old}.idx")));
            let _ = fs::remove_file(path);
            p.report.old_packs_removed += 1;
        }
        let _ = jig_fs::sync_dir(&packs_dir);
    }

    /// Puts the new pack in use. With `keep_old` (something the new pack left out is wanted again) the
    /// old packs stay beside it. Call it with the writers of the project held out.
    pub fn repack_swap(&self, p: &mut PreparedRepack, keep_old: bool) -> Result<()> {
        // What was published since the preparation is flushed before anything is removed.
        self.sync()?;
        let Some(name) = p.name.clone() else {
            return Ok(());
        };
        p.keep_old |= keep_old;
        let mut in_use = self.packs.write().unwrap_or_else(|e| e.into_inner());
        // Packs published since the preparation stay.
        let since: Vec<(String, PathBuf)> = (in_use.packs.iter())
            .filter(|pack| pack.name != name && p.old.iter().all(|(n, _)| *n != pack.name))
            .map(|pack| (pack.name.clone(), pack.path.clone()))
            .collect();
        let new_set = match p.loaded.take() {
            Some((with_old, set)) if with_old == p.keep_old && since.is_empty() => set,
            _ => {
                let mut kept = since;
                if p.keep_old {
                    kept.extend(p.old.iter().cloned());
                }
                self.load_new(&name, true, &kept)
            }
        };
        if new_set.packs.iter().all(|pack| pack.name != name) {
            return Err(JigError::internal("the new pack could not be loaded back"));
        }
        *in_use = Arc::new(new_set);
        if !p.keep_old {
            p.retire = p
                .old
                .iter()
                .filter(|(old, _)| *old != name)
                .cloned()
                .collect();
        }
        Ok(())
    }

    /// Removes at most `max` of the loose copies the new pack made redundant; `true` when none is left.
    /// Call it after [`BlobStore::repack_swap`]. Nobody need be held out: the pack in use has each of
    /// them, durable and read back, and whoever finds the file gone reads it from there. The
    /// folders they were in stay, for whoever is about to put another file in one.
    pub fn repack_remove(&self, p: &mut PreparedRepack, max: usize) -> bool {
        let keep = p.loose.len().saturating_sub(max);
        let in_use = self.packs_snapshot();
        for path in p.loose.drain(keep..) {
            // The only copy of something stays, whatever the packs in use became since.
            let packed = crate::blobs::hash_at(&path).map(|hash| in_use.find(&hash));
            if !matches!(packed, Some(Ok(Some(_)))) {
                continue;
            }
            if self.unlink_loose(&path).is_ok() {
                step("copy removed");
                p.report.loose_removed += 1;
            }
        }
        p.loose.is_empty()
    }

    /// Takes the pack `name` out of use and removes it. The caller has checked that nothing
    /// refers to what it holds, with the writers of the project held out.
    pub fn drop_pack(&self, name: &str) -> Result<()> {
        let dir = self.packs_dir();
        let mut in_use = self.packs.write().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = (in_use.packs.iter())
            .map(|p| p.name.clone())
            .filter(|n| n != name)
            .collect();
        *in_use = Arc::new(PackSet::load(&dir, Some(&names)));
        drop(in_use);
        // The index first: a pack without one is not read.
        fs::remove_file(dir.join(format!("{name}.idx")))?;
        fs::remove_file(dir.join(format!("{name}.pack")))?;
        jig_fs::sync_dir(&dir)?;
        Ok(())
    }

    /// The stored bytes of every blob that is in a pack.
    pub fn packed_stored(&self) -> Vec<(Hash, u64)> {
        let set = self.packs_snapshot();
        set.walk()
            .map_while(Result::ok)
            .map(|(h, _, e)| (h, e.stored))
            .collect()
    }

    /// How many of the packed contents `wanted` picks, and the bytes the packs keep for them.
    pub fn packed_stored_total(&self, wanted: impl Fn(&Hash) -> bool) -> (u64, u64) {
        let set = self.packs_snapshot();
        set.walk()
            .map_while(Result::ok)
            .filter(|(h, ..)| wanted(h))
            .fold((0, 0), |(n, bytes), (_, _, e)| (n + 1, bytes + e.stored))
    }

    /// Writes the carried records, then the old loose blobs; returns the loose paths that were packed.
    #[allow(clippy::too_many_arguments)]
    fn write_pack(
        &self,
        o: &RepackOptions<'_>,
        old: &PackSet,
        keep: &HashSet<Hash>,
        loose: &HashMap<Hash, (PathBuf, u64, i64)>,
        records: &HashSet<Hash>,
        w: &mut Writer,
        rep: &mut RepackReport,
    ) -> Result<Vec<PathBuf>> {
        // placed: depth of every blob already in the new pack; by_size: the same, to find look-alikes.
        let mut placed: HashMap<Hash, u8> = HashMap::new();
        let mut by_size: BTreeSet<(u64, Hash)> = BTreeSet::new();
        let mut carried: Vec<(Hash, usize, Entry)> = Vec::with_capacity(keep.len());
        for h in keep {
            if let Some((pi, e)) = old.find(h)? {
                carried.push((*h, pi, e));
            }
        }
        carried.sort_by_key(|(_, pi, e)| (*pi, e.offset));
        for (h, pi, e) in &carried {
            (o.pause)();
            let pack = &old.packs[*pi];
            if pack.v1 {
                let (base, payload) = pack.read_record(e)?;
                let base = base.map(|b| (b, e.depth));
                w.add(*h, e.size, e.mtime_ns, base, &payload)?;
            } else {
                let raw = pack.read_raw(e)?;
                w.add_raw(*h, e, &raw)?;
            }
            rep.carried += 1;
            // A manifest record is never the base of a delta.
            if pack.is_manifest(e)? {
                continue;
            }
            placed.insert(*h, e.depth);
            by_size.insert((e.size, *h));
        }

        // Bases before the blobs that use them: follow the hints up and emit the oldest first.
        let mut order: Vec<Hash> = Vec::with_capacity(loose.len());
        let mut done: HashSet<Hash> = HashSet::new();
        let mut firsts: Vec<Hash> = loose
            .keys()
            .filter(|h| !records.contains(h))
            .copied()
            .collect();
        firsts.sort();
        for start in firsts {
            let mut chain = Vec::new();
            let mut on_chain: HashSet<Hash> = HashSet::new();
            let mut cur = start;
            while !done.contains(&cur)
                && !records.contains(&cur)
                && loose.contains_key(&cur)
                && on_chain.insert(cur)
            {
                chain.push(cur);
                match o.hints.get(&cur) {
                    Some(b) => cur = *b,
                    None => break,
                }
            }
            for h in chain.into_iter().rev() {
                if done.insert(h) {
                    order.push(h);
                }
            }
        }

        let mut local = Local {
            map: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        };
        let mut packed = Vec::new();
        for h in order {
            (o.pause)();
            let (path, size, mtime) = &loose[&h];
            let bytes = match fs::read(path) {
                Ok(b) if b.len() as u64 == *size && Hash::of(&b) == h => Arc::new(b),
                _ => {
                    rep.skipped_corrupt += 1;
                    continue;
                }
            };
            let mut stored: Option<(Hash, u8, Vec<u8>)> = None;
            if (MIN_DELTA_BLOB..=MAX_DELTA_BLOB).contains(size)
                && let Some((b, bd)) = pick_base(&h, *size, o, &placed, &by_size)
            {
                let base_bytes = match local.map.get(&b) {
                    Some(d) => Some(d.clone()),
                    None => match loose.get(&b) {
                        Some((p, _, _)) => fs::read(p).ok().map(Arc::new),
                        None => self.read_packed(&b).ok().flatten().map(Arc::new),
                    },
                };
                if let Some(base_bytes) = base_bytes
                    && let Some(d) = delta::encode(&base_bytes, &bytes, (*size / 2) as usize)
                {
                    stored = Some((b, bd + 1, d));
                }
            }
            match stored {
                Some((b, depth, d)) => {
                    w.add(h, *size, *mtime, Some((b, depth)), &d)?;
                    placed.insert(h, depth);
                }
                None => {
                    w.add(h, *size, *mtime, None, &bytes)?;
                    placed.insert(h, 0);
                }
            }
            by_size.insert((*size, h));
            rep.loose_packed += 1;
            rep.loose_bytes += size;
            local.insert_within(o.cache_bytes, h, bytes);
            packed.push(path.clone());
        }
        // Oldest first, so that each is checked right after its base.
        let mut by_age: Vec<(i64, Hash)> = records
            .iter()
            .filter_map(|h| loose.get(h).map(|(_, _, mtime)| (*mtime, *h)))
            .collect();
        by_age.sort();
        for (mtime, h) in by_age {
            (o.pause)();
            let (path, size, _) = &loose[&h];
            let Some((record, head)) = fs::read(path)
                .ok()
                .and_then(|r| mlist::check(&r).ok().map(|head| (r, head)))
            else {
                rep.skipped_corrupt += 1;
                continue;
            };
            w.add_manifest(h, head.size, mtime, &record)?;
            rep.loose_packed += 1;
            rep.loose_bytes += size;
            packed.push(path.clone());
        }
        Ok(packed)
    }
}

/// The base to try for blob `h`: its previous version at the same path when the history says so,
/// else (no hint at all) the look-alike by size. `None` when it should stay whole.
fn pick_base(
    h: &Hash,
    size: u64,
    o: &RepackOptions<'_>,
    placed: &HashMap<Hash, u8>,
    by_size: &BTreeSet<(u64, Hash)>,
) -> Option<(Hash, u8)> {
    if let Some(b) = o.hints.get(h)
        && let Some(&d) = placed.get(b)
        && b != h
    {
        return (d < o.max_depth).then_some((*b, d));
    }
    if o.hints.contains_key(h) || !(FALLBACK_MIN..=FALLBACK_MAX).contains(&size) {
        return None;
    }
    let below = by_size.range(..(size, Hash([0; 32]))).next_back();
    let above = by_size.range((size, Hash([0; 32]))..).next();
    let mut best: Option<(u64, Hash)> = None;
    for &(s, b) in below.into_iter().chain(above) {
        let (lo, hi) = (s.min(size), s.max(size));
        let depth = placed.get(&b).copied().unwrap_or(u8::MAX);
        if lo * 4 >= hi * 3
            && depth < o.max_depth
            && b != *h
            && best.is_none_or(|(d, _)| hi - lo < d)
        {
            best = Some((hi - lo, b));
        }
    }
    best.map(|(_, b)| (b, placed[&b]))
}

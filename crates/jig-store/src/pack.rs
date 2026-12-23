//! Packs: immutable files that hold many blobs, some of them as deltas against other blobs.
//!
//! The hash of a blob is always the BLAKE3 of its full content; a pack only changes how the bytes are
//! kept. Loose blobs (`blobs/ab/<rest>`) stay the way new content is written (the hot path of `land`
//! is not slowed down); [`BlobStore::repack`] moves old loose blobs into one pack on request.
//!
//! Files, in `blobs/packs/`:
//! - `<name>.pack`: `JIGPACK1` followed by records. A record is `kind u8` (0 full, 1 delta),
//!   `size u64` (content length), `stored u64` (payload length), the base hash (32 bytes, deltas
//!   only) and the payload (the content itself, or a [`crate::delta`] against the base).
//! - `<name>.idx`: `JIGPIDX1`, pack length, BLAKE3 of the pack, entry count, one entry per blob
//!   (hash, offset, size, stored, mtime, depth, base) sorted by hash, and a BLAKE3 of all of that.
//!   The index is written (atomically, durably) after the pack is complete and verified: **it is
//!   the commit point**. A pack without a valid index is ignored and cleaned up at the next open.
//!
//! Crash safety of a repack: the new pack is written to a temporary name and flushed, every blob in it
//! is read back and checked against its hash, only then is it renamed, its index published and the
//! directory flushed; the loose blobs and the old packs are deleted last. A crash at any point leaves
//! every blob readable (at worst stored twice until the next repack).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jig_types::{Hash, JigError};
use serde::Serialize;

use crate::blobs::BlobStore;
use crate::delta;

type Result<T> = std::result::Result<T, JigError>;

const PACK_MAGIC: &[u8; 8] = b"JIGPACK1";
const IDX_MAGIC: &[u8; 8] = b"JIGPIDX1";
const HDR_FULL: usize = 17;
const HDR_DELTA: usize = 49;
const IDX_ENTRY: usize = 32 + 8 + 8 + 8 + 8 + 1 + 32;
/// Reconstructed contents kept in memory (bases of recent chains).
const CACHE_BYTES: usize = 192 << 20;
/// Blobs smaller than this are kept whole (a delta cannot pay off).
const MIN_DELTA_BLOB: u64 = 128;
/// Blobs bigger than this are kept whole.
const MAX_DELTA_BLOB: u64 = 1 << 30;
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
    fn rec_len(&self) -> u64 {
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
}

impl Pack {
    fn read_raw(&self, e: &Entry) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; e.rec_len() as usize];
        self.file
            .read_exact_at(&mut buf, e.offset)
            .map_err(|err| JigError::corrupt(format!("pack {}: {err}", self.name)))?;
        Ok(buf)
    }

    /// The base (for a delta) and the payload of the record `e`, checked against the index.
    fn read_record(&self, e: &Entry) -> Result<(Option<Hash>, Vec<u8>)> {
        let mut buf = self.read_raw(e)?;
        let delta = e.depth > 0;
        let hdr = if delta { HDR_DELTA } else { HDR_FULL };
        let size = u64::from_le_bytes(buf[1..9].try_into().unwrap_or_default());
        let stored = u64::from_le_bytes(buf[9..17].try_into().unwrap_or_default());
        let base = delta.then(|| {
            let mut b = [0u8; 32];
            b.copy_from_slice(&buf[17..49]);
            Hash(b)
        });
        if (buf[0] == 1) != delta
            || size != e.size
            || stored != e.stored
            || base.is_some_and(|b| b != e.base)
        {
            return Err(JigError::corrupt(format!(
                "pack {}: the record at {} does not match its index",
                self.name, e.offset
            )));
        }
        Ok((base, buf.split_off(hdr)))
    }
}

/// The packs of a store and where each blob is.
#[derive(Debug, Default)]
pub(crate) struct PackSet {
    pub packs: Vec<Pack>,
    pub map: HashMap<Hash, (usize, Entry)>,
    /// Packs that were skipped because their index or file is damaged.
    pub problems: Vec<String>,
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap_or_default())
}

/// Pack length, pack hash and entries.
type Parts = (u64, Hash, Vec<(Hash, Entry)>);

fn parse_idx(bytes: &[u8]) -> Result<Parts> {
    let bad = |m: &str| JigError::corrupt(format!("pack index: {m}"));
    if bytes.len() < 8 + 8 + 32 + 8 + 32 || &bytes[..8] != IDX_MAGIC {
        return Err(bad("wrong header"));
    }
    let body = &bytes[..bytes.len() - 32];
    if blake3::hash(body).as_bytes() != &bytes[bytes.len() - 32..] {
        return Err(bad("checksum does not match"));
    }
    let pack_len = u64_at(bytes, 8);
    let mut ph = [0u8; 32];
    ph.copy_from_slice(&bytes[16..48]);
    let count = u64_at(bytes, 48) as usize;
    if body.len() != 56 + count * IDX_ENTRY {
        return Err(bad("wrong length"));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let at = 56 + i * IDX_ENTRY;
        let mut h = [0u8; 32];
        h.copy_from_slice(&bytes[at..at + 32]);
        let mut b = [0u8; 32];
        b.copy_from_slice(&bytes[at + 65..at + 97]);
        let e = Entry {
            offset: u64_at(bytes, at + 32),
            size: u64_at(bytes, at + 40),
            stored: u64_at(bytes, at + 48),
            mtime_ns: u64_at(bytes, at + 56) as i64,
            depth: bytes[at + 64],
            base: Hash(b),
        };
        if e.offset < 8 || e.offset.saturating_add(e.rec_len()) > pack_len {
            return Err(bad("an entry points outside the pack"));
        }
        out.push((Hash(h), e));
    }
    Ok((pack_len, Hash(ph), out))
}

fn encode_idx(pack_len: u64, pack_hash: &Hash, entries: &[(Hash, Entry)]) -> Vec<u8> {
    let mut sorted: Vec<&(Hash, Entry)> = entries.iter().collect();
    sorted.sort_by_key(|(h, _)| *h);
    let mut out = Vec::with_capacity(56 + sorted.len() * IDX_ENTRY + 32);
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
        let mut set = PackSet::default();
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

    fn add(&mut self, dir: &Path, name: &str) -> Result<()> {
        let idx = fs::read(dir.join(format!("{name}.idx")))?;
        let (pack_len, pack_hash, entries) = parse_idx(&idx)?;
        let path = dir.join(format!("{name}.pack"));
        let file = File::open(&path)?;
        let mut magic = [0u8; 8];
        file.read_exact_at(&mut magic, 0)
            .map_err(|_| JigError::corrupt("pack too short"))?;
        if &magic != PACK_MAGIC || file.metadata()?.len() != pack_len {
            return Err(JigError::corrupt("pack file does not match its index"));
        }
        let pi = self.packs.len();
        self.packs.push(Pack {
            name: name.to_string(),
            file,
            pack_len,
            pack_hash,
            path,
        });
        for (h, e) in entries {
            self.map.insert(h, (pi, e));
        }
        Ok(())
    }
}

/// Reconstructed contents kept in memory, oldest out first.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    map: HashMap<Hash, Arc<Vec<u8>>>,
    order: VecDeque<Hash>,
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

    fn get(&self, h: &Hash) -> Option<Arc<Vec<u8>>> {
        self.map.get(h).cloned()
    }

    fn insert(&mut self, h: Hash, data: Arc<Vec<u8>>) {
        if data.len() > self.cap / 4 || self.map.contains_key(&h) {
            return;
        }
        while self.bytes + data.len() > self.cap {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(d) = self.map.remove(&old) {
                self.bytes -= d.len();
            }
        }
        self.bytes += data.len();
        self.order.push_back(h);
        self.map.insert(h, data);
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads `hash` from `set`, rebuilding it from its chain of deltas and checking its hash.
/// `Ok(None)` when no pack holds it.
pub(crate) fn read_in(set: &PackSet, cache: &Mutex<Cache>, hash: &Hash) -> Result<Option<Vec<u8>>> {
    let Some(&(pi, entry)) = set.map.get(hash) else {
        return Ok(None);
    };
    if let Some(hit) = locked(cache).get(hash) {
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
        if let Some(hit) = locked(cache).get(&base) {
            data = hit;
            break;
        }
        let Some(&(bpi, be)) = set.map.get(&base) else {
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
            c.insert(h, d);
        }
        for (h, d) in done {
            c.insert(h, d);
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
    let Some(&(pi, e)) = set.map.get(hash) else {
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
    let (base, payload) = set.packs[pi].read_record(&e)?;
    let Some(base) = base else {
        return Ok(Some(payload[off as usize..end as usize].to_vec()));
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

/// Writes a pack record by record.
struct Writer {
    out: Option<BufWriter<File>>,
    hasher: blake3::Hasher,
    offset: u64,
    entries: Vec<(Hash, Entry)>,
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
        let offset = self.offset;
        let mut rec = Vec::with_capacity(HDR_DELTA);
        rec.push(u8::from(base.is_some()));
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

    /// Copies a record of another pack as it is (a delta stays a delta).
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
        }
        let hash = Hash(*self.hasher.finalize().as_bytes());
        Ok((self.offset, hash, self.entries))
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

/// What a check of the packs found.
#[derive(Debug, Default, Clone, Serialize)]
pub struct PackCheck {
    pub packs: u64,
    pub objects: u64,
    pub bytes: u64,
    pub problems: Vec<String>,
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

impl BlobStore {
    pub(crate) fn packs_dir(&self) -> PathBuf {
        self.root.join("packs")
    }

    pub(crate) fn packs_snapshot(&self) -> Arc<PackSet> {
        self.packs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn read_packed(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let set = self.packs_snapshot();
        if set.map.is_empty() {
            return Ok(None);
        }
        read_in(&set, &self.cache, hash)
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
                let set = self.packs_snapshot();
                read_range_in(&set, hash, off, len)?
                    .ok_or_else(|| JigError::not_found(format!("blob {hash} does not exist")))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Content length of a blob that is in a pack.
    pub(crate) fn packed_size(&self, hash: &Hash) -> Option<u64> {
        let set = self.packs_snapshot();
        set.map.get(hash).map(|(_, e)| e.size)
    }

    pub(crate) fn packed_mtime(&self, hash: &Hash) -> Option<i64> {
        let set = self.packs_snapshot();
        set.map.get(hash).map(|(_, e)| e.mtime_ns)
    }

    pub(crate) fn packed_contains(&self, hash: &Hash) -> bool {
        let set = self.packs_snapshot();
        !set.map.is_empty() && set.map.contains_key(hash)
    }

    /// Every blob that is in a pack, with its content length.
    pub fn packed_hashes(&self) -> Vec<(Hash, u64)> {
        let set = self.packs_snapshot();
        set.map.iter().map(|(h, (_, e))| (*h, e.size)).collect()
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
            objects: set.map.len() as u64,
            content_bytes: set.map.values().map(|(_, e)| e.size).sum(),
            pack_bytes: set.packs.iter().map(|p| p.pack_len).sum(),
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
        let mut hashes: Vec<(&Hash, &(usize, Entry))> = set.map.iter().collect();
        hashes.sort_by_key(|(_, (pi, e))| (*pi, e.offset));
        for (h, (_, e)) in hashes {
            r.objects += 1;
            r.bytes += e.size;
            if let Err(err) = read_in(&set, &cache, h) {
                r.problems.push(format!("{h}: {}", err.message));
            }
        }
        r
    }

    /// Writes blob `hash` to `dest` (a new file) and returns the modification time of the stored blob.
    /// A loose blob is cloned; a packed one is rebuilt and checked.
    pub fn copy_to(&self, hash: &Hash, dest: &Path) -> Result<i64> {
        let loose = self.get_path(hash);
        match jig_fs::lstat(&loose) {
            Ok(st) => {
                self.check_loose(hash)?;
                jig_fs::clone_or_copy_file(&loose, dest)?;
                return Ok(st.mtime_ns);
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            Err(_) => {}
        }
        match self.read_packed(hash)? {
            Some(bytes) => {
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o644)
                    .open(dest)?;
                f.write_all(&bytes)?;
                Ok(self.packed_mtime(hash).unwrap_or(0))
            }
            None => Err(JigError::not_found(format!("blob {hash} does not exist"))),
        }
    }

    /// A path from which the blob can be read as a file: its own when loose, else a copy rebuilt in
    /// `blobs/.cat/` (removed when the store is next opened).
    pub fn readable_path(&self, hash: &Hash) -> Result<PathBuf> {
        let loose = self.get_path(hash);
        if fs::symlink_metadata(&loose).is_ok() {
            self.check_loose(hash)?;
            return Ok(loose);
        }
        let Some(bytes) = self.read_packed(hash)? else {
            return Ok(loose);
        };
        let dir = self.root.join(".cat");
        fs::create_dir_all(&dir)?;
        let path = dir.join(hash.to_hex());
        if fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64) {
            return Ok(path);
        }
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
        jig_fs::fsync_submit(&f)?;
        drop(f);
        fs::rename(&tmp, &path)?;
        Ok(path)
    }

    pub(crate) fn list_loose(&self, grace: Duration) -> Vec<(Hash, PathBuf, u64, i64)> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(&self.root) else {
            return out;
        };
        let now = SystemTime::now();
        for shard in rd.flatten() {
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

    /// Moves old loose blobs into one pack, storing versions of the same file as deltas.
    ///
    /// The old packs are merged into the new one (their deltas are copied as they are), blobs nothing
    /// refers to are dropped, and the loose copies and the old packs are deleted only after the new
    /// pack is durable and every blob in it has been read back and checked. The caller must keep
    /// operations that create references out meanwhile (the project's gate) and must have run
    /// [`BlobStore::sync`]-compatible writers only: blobs younger than `grace` are never touched.
    pub fn repack(&self, o: &RepackOptions<'_>) -> Result<RepackReport> {
        let started = Instant::now();
        let mut prepared = self.repack_prepare(o)?;
        if !o.dry_run {
            self.repack_swap(&mut prepared, false)?;
            while !self.repack_remove(&mut prepared, usize::MAX)? {}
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
        for (h, path, size, mtime) in self.list_loose(o.grace) {
            if old.map.contains_key(&h) {
                loose_dups.push((h, path));
            } else if (o.is_live)(&h) {
                loose.insert(h, (path, size, mtime));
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
        let mut keep: HashSet<Hash> = old
            .map
            .keys()
            .filter(|h| !o.keep_old_packs && (o.is_live)(h))
            .copied()
            .collect();
        let mut stack: Vec<Hash> = keep.iter().copied().collect();
        while let Some(h) = stack.pop() {
            let Some((_, e)) = old.map.get(&h) else {
                continue;
            };
            if e.depth > 0 {
                if !old.map.contains_key(&e.base) {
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
        let dropped: Vec<Hash> = if o.keep_old_packs {
            Vec::new()
        } else {
            old.map
                .keys()
                .filter(|h| !keep.contains(h))
                .copied()
                .collect()
        };
        rep.dropped_unreferenced = dropped.len() as u64;
        // Loose copies of blobs a pack that stays already holds.
        let dups: Vec<PathBuf> = loose_dups
            .into_iter()
            .filter(|(h, _)| o.keep_old_packs || keep.contains(h))
            .map(|(_, p)| p)
            .collect();
        let nothing_new = loose.is_empty()
            && (o.keep_old_packs || (rep.dropped_unreferenced == 0 && old.packs.len() <= 1));
        if nothing_new {
            rep.nothing_to_do = dups.is_empty();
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
        let built = self.write_pack(o, &old, &keep, &loose, &mut w, &mut rep);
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

        // 4. Read every blob back from the temporary pack before anything is published.
        let verified = (|| -> Result<()> {
            let mut set = PackSet::default();
            set.packs.push(Pack {
                name: name.clone(),
                file: File::open(&tmp_pack)?,
                pack_len,
                pack_hash,
                path: tmp_pack.clone(),
            });
            for (h, e) in &entries {
                set.map.insert(*h, (0, *e));
            }
            let cache = Mutex::new(Cache::new(o.cache_bytes.min(CACHE_BYTES)));
            let mut order: Vec<&(Hash, Entry)> = entries.iter().collect();
            order.sort_by_key(|(_, e)| e.offset);
            for (h, _) in order {
                read_in(&set, &cache, h)?
                    .ok_or_else(|| JigError::internal("a blob of the new pack is missing"))?;
            }
            Ok(())
        })();
        if let Err(e) = verified {
            let _ = fs::remove_file(&tmp_pack);
            return Err(JigError::corrupt(format!(
                "repack aborted, nothing was changed: the new pack failed its check ({})",
                e.message
            )));
        }

        // 5. Publish: pack renamed, directory flushed, then the index (the commit point).
        let final_pack = packs_dir.join(format!("{name}.pack"));
        let final_idx = packs_dir.join(format!("{name}.idx"));
        fs::rename(&tmp_pack, &final_pack)?;
        jig_fs::sync_dir(&packs_dir)?;
        jig_fs::write_atomic(
            &final_idx,
            &encode_idx(pack_len, &pack_hash, &entries),
            jig_fs::WriteOptions {
                mode: 0o444,
                durable: true,
            },
        )?;
        rep.ms = started.elapsed().as_millis() as u64;
        let mut remove = packed_loose;
        remove.extend(dups);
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
        })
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
        let packs_dir = self.packs_dir();
        let mut names = vec![name.clone()];
        if p.keep_old {
            names.extend(p.old.iter().map(|(n, _)| n.clone()));
        }
        let new_set = PackSet::load(&packs_dir, Some(&names));
        if new_set.packs.iter().all(|pack| pack.name != name) {
            return Err(JigError::internal("the new pack could not be loaded back"));
        }
        *self.packs.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(new_set);
        if !p.keep_old {
            for (old, path) in &p.old {
                if *old != name {
                    let _ = fs::remove_file(packs_dir.join(format!("{old}.idx")));
                    let _ = fs::remove_file(path);
                    p.report.old_packs_removed += 1;
                }
            }
        }
        let _ = jig_fs::sync_dir(&packs_dir);
        Ok(())
    }

    /// Removes at most `max` of the loose copies the new pack made redundant; `true` when none is left.
    /// Call it after [`BlobStore::repack_swap`], with the writers of the project held out.
    pub fn repack_remove(&self, p: &mut PreparedRepack, max: usize) -> Result<bool> {
        let keep = p.loose.len().saturating_sub(max);
        let mut touched: BTreeSet<PathBuf> = BTreeSet::new();
        for path in p.loose.drain(keep..) {
            if fs::remove_file(&path).is_ok() {
                p.report.loose_removed += 1;
            }
            if let Some(d) = path.parent() {
                touched.insert(d.to_path_buf());
            }
        }
        for d in touched {
            let _ = fs::remove_dir(&d); // only when empty
        }
        self.forget_usage();
        Ok(p.loose.is_empty())
    }

    /// The stored bytes of every blob that is in a pack.
    pub fn packed_stored(&self) -> Vec<(Hash, u64)> {
        let set = self.packs_snapshot();
        set.map.iter().map(|(h, (_, e))| (*h, e.stored)).collect()
    }

    /// Writes the carried records, then the old loose blobs; returns the loose paths that were packed.
    fn write_pack(
        &self,
        o: &RepackOptions<'_>,
        old: &PackSet,
        keep: &HashSet<Hash>,
        loose: &HashMap<Hash, (PathBuf, u64, i64)>,
        w: &mut Writer,
        rep: &mut RepackReport,
    ) -> Result<Vec<PathBuf>> {
        // placed: depth of every blob already in the new pack; by_size: the same, to find look-alikes.
        let mut placed: HashMap<Hash, u8> = HashMap::new();
        let mut by_size: BTreeSet<(u64, Hash)> = BTreeSet::new();
        let mut carried: Vec<(Hash, usize, Entry)> = keep
            .iter()
            .filter_map(|h| old.map.get(h).map(|(pi, e)| (*h, *pi, *e)))
            .collect();
        carried.sort_by_key(|(_, pi, e)| (*pi, e.offset));
        for (h, pi, e) in &carried {
            let raw = old.packs[*pi].read_raw(e)?;
            w.add_raw(*h, e, &raw)?;
            placed.insert(*h, e.depth);
            by_size.insert((e.size, *h));
            rep.carried += 1;
        }

        // Bases before the blobs that use them: follow the hints up and emit the oldest first.
        let mut order: Vec<Hash> = Vec::with_capacity(loose.len());
        let mut done: HashSet<Hash> = HashSet::new();
        let mut firsts: Vec<Hash> = loose.keys().copied().collect();
        firsts.sort();
        for start in firsts {
            let mut chain = Vec::new();
            let mut on_chain: HashSet<Hash> = HashSet::new();
            let mut cur = start;
            while !done.contains(&cur) && loose.contains_key(&cur) && on_chain.insert(cur) {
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

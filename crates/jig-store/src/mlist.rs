//! How a manifest is kept: what changed against another manifest, and a whole one every
//! [`FULL_EVERY`] links. The manifest's name stays the BLAKE3 of its canonical JSON
//! ([`jig_types::Manifest::canonical_bytes`]); this binary list is only the way it is stored.
//!
//! A record is `JML1`, `flags u8` (1: has a base, 2: the body is zstd), `depth u8` (links down to a
//! whole list), `size u64` (length of the canonical JSON), the base hash (32 bytes, only with a
//! base), `body_len u32` (uncompressed), `crc32 u32` (of all the above and the uncompressed body) and
//! the body: `count`, then one operation per changed path in path order. An operation is a tag
//! (0 removed, 1 file, 2 executable file, 3 symlink, 4 empty directory; 0x80: has mode bits), the
//! bytes shared with the previous path, the rest of the path, and unless removed the content hash,
//! the size and the mode. Numbers in the body are LEB128.
//!
//! A record names its base, so what depends on one is found by reading headers, and can be written
//! again against another base (or whole) under the same name: nothing outside changes.

use std::borrow::Cow;
use std::collections::BTreeMap;

use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, JigError, Manifest, RelPath};

use crate::zframe;

type Result<T> = std::result::Result<T, JigError>;

/// Every how many links of a chain the list is written whole. Only writing looks at it: a reader
/// follows whatever chain the depth byte can count.
pub const FULL_EVERY: u8 = 200;

const MAGIC: &[u8; 4] = b"JML1";
const HAS_BASE: u8 = 1;
const ZSTD: u8 = 2;
const HAS_MODE: u8 = 0x80;

/// The fixed part of a record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Header {
    pub base: Option<Hash>,
    /// Records to apply under this one before reaching a whole list.
    pub depth: u8,
    /// Length of the canonical JSON.
    pub size: u64,
    flags: u8,
    body_len: u32,
    crc: u32,
    /// Where the stored body starts.
    start: usize,
}

/// The most bytes [`header`] needs.
pub(crate) const HEADER_MAX: usize = 4 + 1 + 1 + 8 + 32 + 4 + 4;

fn bad(what: &str) -> JigError {
    JigError::corrupt(format!("manifest record: {what}"))
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = at.checked_add(n).ok_or_else(|| bad("cut short"))?;
    let part = bytes.get(*at..end).ok_or_else(|| bad("cut short"))?;
    *at = end;
    Ok(part)
}

fn array<const N: usize>(bytes: &[u8], at: &mut usize) -> Result<[u8; N]> {
    take(bytes, at, N)?.try_into().map_err(|_| bad("cut short"))
}

/// Reads the header of a record (its first [`HEADER_MAX`] bytes are enough).
pub(crate) fn header(record: &[u8]) -> Result<Header> {
    let mut at = 0;
    if take(record, &mut at, 4)? != MAGIC {
        return Err(bad("wrong header"));
    }
    let [flags, depth] = array(record, &mut at)?;
    let size = u64::from_le_bytes(array(record, &mut at)?);
    let base = if flags & HAS_BASE != 0 {
        Some(Hash(array(record, &mut at)?))
    } else {
        None
    };
    if flags & !(HAS_BASE | ZSTD) != 0 || base.is_some() != (depth > 0) {
        return Err(bad("wrong flags or depth"));
    }
    let body_len = u32::from_le_bytes(array(record, &mut at)?);
    let crc = u32::from_le_bytes(array(record, &mut at)?);
    Ok(Header {
        base,
        depth,
        size,
        flags,
        body_len,
        crc,
        start: at,
    })
}

fn checksum(head: &[u8], body: &[u8]) -> u32 {
    let mut crc = crc32fast::Hasher::new();
    crc.update(head);
    crc.update(body);
    crc.finalize()
}

/// The uncompressed body of a record, checked against its checksum.
fn body(record: &[u8]) -> Result<(Header, Cow<'_, [u8]>)> {
    let h = header(record)?;
    let stored = &record[h.start..];
    let body = if h.flags & ZSTD != 0 {
        Cow::Owned(zframe::decompress(stored, u64::from(h.body_len))?)
    } else {
        Cow::Borrowed(stored)
    };
    if body.len() != h.body_len as usize || checksum(&record[..h.start - 4], &body) != h.crc {
        return Err(bad("checksum does not match"));
    }
    Ok((h, body))
}

fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn number(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut n = 0u64;
    for shift in (0..64).step_by(7) {
        let [b] = array(bytes, at)?;
        n |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Ok(n);
        }
    }
    Err(bad("number too long"))
}

/// One changed path: `None` removes it.
type Op<'a> = (&'a RelPath, Option<&'a Entry>);

/// The entries the canonical JSON holds: without the directories that hold something.
fn canonical(m: &Manifest) -> Cow<'_, Manifest> {
    if m.entries.values().all(|e| e.kind != EntryKind::Dir) {
        return Cow::Borrowed(m);
    }
    let mut pruned = m.clone();
    pruned.prune_dirs();
    Cow::Owned(pruned)
}

/// What turns `from` into `to`, in path order.
fn operations<'a>(from: &'a Manifest, to: &'a Manifest) -> Vec<Op<'a>> {
    let mut old = from.entries.iter().peekable();
    let mut new = to.entries.iter().peekable();
    let mut ops = Vec::new();
    loop {
        match (old.peek().copied(), new.peek().copied()) {
            (Some((a, x)), Some((b, y))) => match a.cmp(b) {
                std::cmp::Ordering::Less => {
                    ops.push((a, None));
                    old.next();
                }
                std::cmp::Ordering::Greater => {
                    ops.push((b, Some(y)));
                    new.next();
                }
                std::cmp::Ordering::Equal => {
                    if x != y {
                        ops.push((b, Some(y)));
                    }
                    old.next();
                    new.next();
                }
            },
            (Some((a, _)), None) => {
                ops.push((a, None));
                old.next();
            }
            (None, Some((b, y))) => {
                ops.push((b, Some(y)));
                new.next();
            }
            (None, None) => return ops,
        }
    }
}

fn write_ops(ops: &[Op<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    put_number(&mut out, ops.len() as u64);
    let mut previous: &[u8] = b"";
    for (path, entry) in ops {
        let path = path.as_str().as_bytes();
        let tag = entry.map_or(0, |e| {
            let kind = match e.kind {
                EntryKind::File { executable: false } => 1,
                EntryKind::File { executable: true } => 2,
                EntryKind::Symlink => 3,
                EntryKind::Dir => 4,
            };
            kind | if e.mode.is_some() { HAS_MODE } else { 0 }
        });
        out.push(tag);
        let shared = previous
            .iter()
            .zip(path)
            .take_while(|(a, b)| a == b)
            .count();
        put_number(&mut out, shared as u64);
        put_number(&mut out, (path.len() - shared) as u64);
        out.extend_from_slice(&path[shared..]);
        previous = path;
        if let Some(e) = entry {
            out.extend_from_slice(&e.hash.0);
            put_number(&mut out, e.size);
            if let Some(mode) = e.mode {
                put_number(&mut out, u64::from(mode));
            }
        }
    }
    out
}

/// Calls `f` with each operation of `body` until it answers `false`.
fn each_op(body: &[u8], mut f: impl FnMut(&[u8], Option<Entry>) -> Result<bool>) -> Result<()> {
    let mut at = 0;
    let count = number(body, &mut at)?;
    let mut path: Vec<u8> = Vec::new();
    for _ in 0..count {
        let [tag] = array(body, &mut at)?;
        let shared = number(body, &mut at)? as usize;
        let rest = number(body, &mut at)? as usize;
        if shared > path.len() {
            return Err(bad("a path shares more than there is"));
        }
        path.truncate(shared);
        path.extend_from_slice(take(body, &mut at, rest)?);
        let entry = if tag == 0 {
            None
        } else {
            let kind = match tag & !HAS_MODE {
                1 => EntryKind::File { executable: false },
                2 => EntryKind::File { executable: true },
                3 => EntryKind::Symlink,
                4 => EntryKind::Dir,
                _ => return Err(bad("unknown kind")),
            };
            let hash = Hash(array(body, &mut at)?);
            let size = number(body, &mut at)?;
            let mode = if tag & HAS_MODE != 0 {
                Some(u16::try_from(number(body, &mut at)?).map_err(|_| bad("mode too big"))?)
            } else {
                None
            };
            Some(Entry {
                kind,
                hash,
                size,
                mode,
            })
        };
        if !f(&path, entry)? {
            break;
        }
    }
    Ok(())
}

fn rel_path(bytes: &[u8]) -> Result<RelPath> {
    let text = std::str::from_utf8(bytes).map_err(|_| bad("a path is not UTF-8"))?;
    RelPath::new(text).map_err(|e| bad(&e.message))
}

/// The canonical hash and length of `tree`, serialised straight into the hasher.
pub fn manifest_name(tree: &Manifest) -> Result<(Hash, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut size = Counted(&mut hasher, 0);
    serde_json::to_writer(&mut size, tree).map_err(|e| bad(&e.to_string()))?;
    let size = size.1;
    Ok((Hash(*hasher.finalize().as_bytes()), size))
}

struct Counted<'a>(&'a mut blake3::Hasher, u64);

impl std::io::Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        self.1 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The manifest a record is written against.
#[derive(Debug, Clone, Copy)]
pub struct ManifestBase<'a> {
    pub hash: Hash,
    pub tree: &'a Manifest,
    /// The depth of its own record; 0 when it is kept whole.
    pub depth: u8,
}

/// A record as a store keeps it, byte for byte: what a client builds and a server verifies.
#[derive(Debug, Clone)]
pub struct ManifestRecord {
    /// The hash of the manifest it keeps (of its canonical JSON).
    pub hash: Hash,
    pub depth: u8,
    pub bytes: Vec<u8>,
}

/// The record that keeps `tree` as changes against `base`: whole without one, every
/// [`FULL_EVERY`] links, or when the changes are most of the tree.
pub fn manifest_record(tree: &Manifest, base: Option<ManifestBase<'_>>) -> Result<ManifestRecord> {
    let (hash, size) = manifest_name(tree)?;
    let bytes = encode(tree, size, base.map(|b| (b.hash, b.tree, b.depth)))?;
    let depth = header(&bytes)?.depth;
    Ok(ManifestRecord { hash, depth, bytes })
}

/// The base a record names and its depth.
pub fn manifest_record_base(record: &[u8]) -> Result<(Option<Hash>, u8)> {
    header(record).map(|h| (h.base, h.depth))
}

/// Rebuilds the tree a record keeps over `base`, the tree of the base it names (ignored for a whole
/// one), and checks it is the manifest `hash`.
pub fn manifest_from_record(record: &[u8], base: &Manifest, hash: &Hash) -> Result<Manifest> {
    let head = header(record)?;
    let mut entries = match head.base {
        Some(_) => base.entries.clone(),
        None => BTreeMap::new(),
    };
    apply(record, &mut entries)?;
    let tree = Manifest::from_entries(entries).map_err(|e| bad(&e.message))?;
    if manifest_name(&tree)? != (*hash, head.size) {
        return Err(bad("it does not rebuild the manifest it is named after"));
    }
    Ok(tree)
}

/// The record that keeps `tree`, whose canonical JSON is `size` bytes long, as changes against
/// `base` (its hash, its tree and its depth). Whole without a base, when the chain under it is full,
/// or when the changes are most of the tree.
pub(crate) fn encode(
    tree: &Manifest,
    size: u64,
    base: Option<(Hash, &Manifest, u8)>,
) -> Result<Vec<u8>> {
    let tree = canonical(tree);
    let empty = Manifest::new();
    let mut chosen = None;
    if let Some((hash, from, depth)) = base
        && depth < FULL_EVERY - 1
    {
        let from = canonical(from);
        let ops = operations(&from, &tree);
        if ops.len() <= tree.len() / 2 + 8 {
            chosen = Some((Some(hash), depth + 1, write_ops(&ops)));
        }
    }
    let (base, depth, body) =
        chosen.unwrap_or_else(|| (None, 0, write_ops(&operations(&empty, &tree))));
    assemble(size, base, depth, &body)
}

/// Like [`encode`] for who already knows what changed: `changes`, in path order, are all that turns
/// the tree of `base` (its hash and depth) into `tree`, neither with a directory that holds
/// something. Nothing is compared, so the cost is that of the change.
pub(crate) fn encode_changes(
    tree: &Manifest,
    size: u64,
    base: Option<(Hash, u8)>,
    changes: &[Change],
) -> Result<Vec<u8>> {
    if let Some((hash, depth)) = base
        && depth < FULL_EVERY - 1
        && changes.len() <= tree.len() / 2 + 8
    {
        let ops: Vec<Op<'_>> = (changes.iter())
            .map(|c| match &c.op {
                ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => (&c.path, Some(e)),
                ChangeOp::Delete(_) => (&c.path, None),
            })
            .collect();
        return assemble(size, Some(hash), depth + 1, &write_ops(&ops));
    }
    let empty = Manifest::new();
    assemble(size, None, 0, &write_ops(&operations(&empty, tree)))
}

fn assemble(size: u64, base: Option<Hash>, depth: u8, body: &[u8]) -> Result<Vec<u8>> {
    let body_len = u32::try_from(body.len()).map_err(|_| bad("too big"))?;
    let packed = zframe::Compressor::new()?.shrink(body, u64::from(body_len))?;
    let mut out = Vec::with_capacity(HEADER_MAX + packed.as_ref().map_or(body.len(), Vec::len));
    out.extend_from_slice(MAGIC);
    let flags = if base.is_some() { HAS_BASE } else { 0 } | if packed.is_some() { ZSTD } else { 0 };
    out.extend_from_slice(&[flags, depth]);
    out.extend_from_slice(&size.to_le_bytes());
    if let Some(base) = base {
        out.extend_from_slice(&base.0);
    }
    out.extend_from_slice(&body_len.to_le_bytes());
    let crc = checksum(&out, body);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(packed.as_deref().unwrap_or(body));
    Ok(out)
}

/// Applies a record on `entries`, the entries of its base (none for a whole one). The caller builds
/// the tree once, after the last record of the chain, and checks its canonical hash.
pub(crate) fn apply(record: &[u8], entries: &mut BTreeMap<RelPath, Entry>) -> Result<()> {
    let (_, body) = body(record)?;
    each_op(&body, |path, entry| {
        let path = rel_path(path)?;
        match entry {
            Some(e) => entries.insert(path, e),
            None => entries.remove(&path),
        };
        Ok(true)
    })
}

/// Whether the record is whole and its checksum holds.
pub(crate) fn check(record: &[u8]) -> Result<Header> {
    body(record).map(|(h, _)| h)
}

/// What a record says of `path`: `None` nothing (ask its base), `Some(None)` removed. As [`apply`]
/// does, the last operation on the path is the one that counts, in whatever order they come.
pub(crate) fn find(record: &[u8], path: &RelPath) -> Result<Option<Option<Entry>>> {
    let (_, body) = body(record)?;
    let wanted = path.as_str().as_bytes();
    let mut found = None;
    each_op(&body, |at, entry| {
        // `apply` takes a path in NFC: a record that came spelled otherwise names the same one.
        if at == wanted || (!at.is_ascii() && rel_path(at)? == *path) {
            found = Some(entry);
        }
        Ok(true)
    })?;
    Ok(found)
}

/// The operations of a record, in the order they apply; `None` removes the path.
pub(crate) fn changes(record: &[u8]) -> Result<Vec<(RelPath, Option<Entry>)>> {
    let (_, body) = body(record)?;
    let mut out = Vec::new();
    each_op(&body, |path, entry| {
        out.push((rel_path(path)?, entry));
        Ok(true)
    })?;
    Ok(out)
}

/// The content hashes a record names (those of the entries it sets).
pub(crate) fn contents(record: &[u8]) -> Result<Vec<Hash>> {
    let (_, body) = body(record)?;
    let mut out = Vec::new();
    each_op(&body, |_, entry| {
        out.extend(entry.map(|e| e.hash));
        Ok(true)
    })?;
    Ok(out)
}

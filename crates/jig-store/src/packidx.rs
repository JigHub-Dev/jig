//! A pack's index, searched where it is. The entries are sorted by hash, so what stays in memory is
//! a fanout (where each hash prefix starts): a lookup reads the few entries of one prefix, and a
//! walk streams the file.

use std::borrow::Cow;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use jig_types::{Hash, JigError};

use crate::pack::Entry;

type Result<T> = std::result::Result<T, JigError>;

pub(crate) const IDX_MAGIC: &[u8; 8] = b"JIGPIDX1";
pub(crate) const IDX_HEADER: usize = 56;
pub(crate) const IDX_ENTRY: usize = 32 + 8 + 8 + 8 + 8 + 1 + 32;
const IDX_SUM: usize = 32;
/// Entries read at a time by the check at opening and by a walk.
const CHUNK: usize = 2048;
/// The fanout grows with the index so that a prefix holds about this many entries.
const PER_PREFIX: u64 = 32;
const MIN_BITS: u32 = 8;
const MAX_BITS: u32 = 20;

#[derive(Debug)]
enum Bytes {
    File(File),
    /// The index of a pack that is not published yet.
    Mem(Vec<u8>),
}

#[derive(Debug)]
pub(crate) struct Index {
    bytes: Bytes,
    pub pack_len: u64,
    pub pack_hash: Hash,
    count: usize,
    bits: u32,
    /// The first entry of each prefix, and `count` at the end.
    fan: Vec<u32>,
}

fn bad(what: &str) -> JigError {
    JigError::corrupt(format!("pack index: {what}"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap_or_default())
}

fn fan_bits(count: usize) -> u32 {
    (count as u64 / PER_PREFIX)
        .next_power_of_two()
        .trailing_zeros()
        .clamp(MIN_BITS, MAX_BITS)
}

fn prefix(hash: &[u8], bits: u32) -> usize {
    (u32::from_be_bytes(hash[..4].try_into().unwrap_or_default()) >> (32 - bits)) as usize
}

fn decode(raw: &[u8], pack_len: u64) -> Result<(Hash, Entry)> {
    let mut h = [0u8; 32];
    h.copy_from_slice(&raw[..32]);
    let mut b = [0u8; 32];
    b.copy_from_slice(&raw[65..IDX_ENTRY]);
    let e = Entry {
        offset: u64_at(raw, 32),
        size: u64_at(raw, 40),
        stored: u64_at(raw, 48),
        mtime_ns: u64_at(raw, 56) as i64,
        depth: raw[64],
        base: Hash(b),
    };
    if e.offset < 8 || e.offset.saturating_add(e.rec_len()) > pack_len {
        return Err(bad("an entry points outside the pack"));
    }
    Ok((Hash(h), e))
}

impl Bytes {
    fn len(&self) -> Result<u64> {
        Ok(match self {
            Bytes::File(f) => f.metadata()?.len(),
            Bytes::Mem(b) => b.len() as u64,
        })
    }

    /// `len` bytes from `at`; `buf` is where they go when they come from a file.
    fn read<'a>(&'a self, at: u64, len: usize, buf: &'a mut Vec<u8>) -> Result<&'a [u8]> {
        match self {
            Bytes::File(f) => {
                buf.resize(len, 0);
                f.read_exact_at(buf, at).map_err(|e| bad(&e.to_string()))?;
                Ok(buf)
            }
            Bytes::Mem(b) => b
                .get(at as usize..at as usize + len)
                .ok_or_else(|| bad("wrong length")),
        }
    }
}

impl Index {
    pub(crate) fn open(path: &Path) -> Result<Index> {
        Index::check(Bytes::File(File::open(path)?))
    }

    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Result<Index> {
        Index::check(Bytes::Mem(bytes))
    }

    /// Reads the whole index once, in chunks: its checksum, its order and every entry.
    fn check(bytes: Bytes) -> Result<Index> {
        let len = bytes.len()?;
        if len < (IDX_HEADER + IDX_SUM) as u64 {
            return Err(bad("wrong header"));
        }
        let mut buf = Vec::new();
        let mut hasher = blake3::Hasher::new();
        let (pack_len, pack_hash, count) = {
            let head = bytes.read(0, IDX_HEADER, &mut buf)?;
            if &head[..8] != IDX_MAGIC {
                return Err(bad("wrong header"));
            }
            hasher.update(head);
            let mut ph = [0u8; 32];
            ph.copy_from_slice(&head[16..48]);
            (u64_at(head, 8), Hash(ph), u64_at(head, 48))
        };
        let body = len - (IDX_HEADER + IDX_SUM) as u64;
        if count > u64::from(u32::MAX) || count.checked_mul(IDX_ENTRY as u64) != Some(body) {
            return Err(bad("wrong length"));
        }
        let count = count as usize;
        let bits = fan_bits(count);
        let mut fan = vec![0u32; (1 << bits) + 1];
        let mut last = [0u8; 32];
        let mut wrong: Option<JigError> = None;
        let mut at = 0;
        while at < count {
            let n = CHUNK.min(count - at);
            let chunk = bytes.read(
                (IDX_HEADER + at * IDX_ENTRY) as u64,
                n * IDX_ENTRY,
                &mut buf,
            )?;
            hasher.update(chunk);
            for raw in chunk.as_chunks::<IDX_ENTRY>().0 {
                if let Err(e) = decode(raw, pack_len) {
                    wrong.get_or_insert(e);
                }
                if raw[..32] < last[..] {
                    wrong.get_or_insert_with(|| bad("entries out of order"));
                }
                last.copy_from_slice(&raw[..32]);
                fan[prefix(raw, bits) + 1] += 1;
            }
            at += n;
        }
        let sum = bytes.read(len - IDX_SUM as u64, IDX_SUM, &mut buf)?;
        if hasher.finalize().as_bytes() != sum {
            return Err(bad("checksum does not match"));
        }
        if let Some(e) = wrong {
            return Err(e);
        }
        for i in 1..fan.len() {
            fan[i] += fan[i - 1];
        }
        Ok(Index {
            bytes,
            pack_len,
            pack_hash,
            count,
            bits,
            fan,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The entry of `hash` (the last one, if the pack holds it twice).
    pub(crate) fn find(&self, hash: &Hash) -> Result<Option<Entry>> {
        let p = prefix(&hash.0, self.bits);
        let (from, to) = (self.fan[p] as usize, self.fan[p + 1] as usize);
        if from == to {
            return Ok(None);
        }
        let mut buf = Vec::new();
        let slice = self.bytes.read(
            (IDX_HEADER + from * IDX_ENTRY) as u64,
            (to - from) * IDX_ENTRY,
            &mut buf,
        )?;
        let (mut lo, mut hi) = (0, to - from);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if slice[mid * IDX_ENTRY..mid * IDX_ENTRY + 32] <= hash.0[..] {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let Some(i) = lo.checked_sub(1) else {
            return Ok(None);
        };
        let raw = &slice[i * IDX_ENTRY..(i + 1) * IDX_ENTRY];
        if raw[..32] != hash.0 {
            return Ok(None);
        }
        Ok(Some(decode(raw, self.pack_len)?.1))
    }

    /// Every entry in hash order, each hash once.
    pub(crate) fn walk(&self) -> Walk<'_> {
        Walk {
            idx: self,
            next: 0,
            from: 0,
            chunk: Cow::Borrowed(&[]),
        }
    }
}

pub(crate) struct Walk<'a> {
    idx: &'a Index,
    next: usize,
    /// The entry `chunk` starts at.
    from: usize,
    chunk: Cow<'a, [u8]>,
}

impl Walk<'_> {
    fn raw(&mut self, i: usize) -> Result<&[u8]> {
        if i < self.from || i >= self.from + self.chunk.len() / IDX_ENTRY {
            let n = CHUNK.min(self.idx.count - i);
            let (at, len) = ((IDX_HEADER + i * IDX_ENTRY) as u64, n * IDX_ENTRY);
            let mut buf = std::mem::take(&mut self.chunk).into_owned();
            self.chunk = match &self.idx.bytes {
                Bytes::File(_) => {
                    self.idx.bytes.read(at, len, &mut buf)?;
                    Cow::Owned(buf)
                }
                Bytes::Mem(b) => Cow::Borrowed(&b[at as usize..at as usize + len]),
            };
            self.from = i;
        }
        let at = (i - self.from) * IDX_ENTRY;
        Ok(&self.chunk[at..at + IDX_ENTRY])
    }

    fn step(&mut self) -> Result<(Hash, Entry)> {
        loop {
            let pack_len = self.idx.pack_len;
            let found = decode(self.raw(self.next)?, pack_len)?;
            self.next += 1;
            if self.next == self.idx.count || self.raw(self.next)?[..32] != found.0.0 {
                return Ok(found);
            }
        }
    }
}

impl Iterator for Walk<'_> {
    type Item = Result<(Hash, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.idx.count {
            return None;
        }
        let found = self.step();
        if found.is_err() {
            // One error ends the walk.
            self.next = self.idx.count;
        }
        Some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::encode_idx;

    fn entry(offset: u64) -> Entry {
        Entry {
            offset,
            size: 1,
            stored: 1,
            mtime_ns: 5,
            depth: 0,
            base: Hash([0; 32]),
        }
    }

    fn entries(n: u64) -> Vec<(Hash, Entry)> {
        (0..n)
            .map(|i| (Hash::of(&i.to_le_bytes()), entry(8 + i * 18)))
            .collect()
    }

    fn resum(bytes: &mut [u8]) {
        let body = bytes.len() - IDX_SUM;
        let sum = blake3::hash(&bytes[..body]);
        bytes[body..].copy_from_slice(sum.as_bytes());
    }

    #[test]
    fn finds_and_walks_what_was_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        for n in [0u64, 1, 5000, 20_000] {
            let all = entries(n);
            let bytes = encode_idx(8 + n * 18, &Hash([1; 32]), &all);
            let path = dir.path().join(format!("{n}.idx"));
            std::fs::write(&path, &bytes).expect("write");
            for idx in [
                Index::open(&path).expect("file"),
                Index::from_bytes(bytes).expect("memory"),
            ] {
                for (h, e) in &all {
                    let found = idx.find(h).expect("read").expect("present");
                    assert_eq!(found.offset, e.offset);
                }
                assert!(idx.find(&Hash::of(b"absent")).expect("read").is_none());
                assert!(idx.find(&Hash([0; 32])).expect("read").is_none());
                assert!(idx.find(&Hash([255; 32])).expect("read").is_none());
                let walked: Vec<Hash> = idx.walk().map(|r| r.expect("read").0).collect();
                let mut want: Vec<Hash> = all.iter().map(|(h, _)| *h).collect();
                want.sort();
                assert_eq!(walked, want);
            }
        }
    }

    #[test]
    fn a_hash_twice_reads_as_its_last_entry() {
        let h = Hash::of(b"twice");
        let all = [(h, entry(8)), (h, entry(26))];
        let idx = Index::from_bytes(encode_idx(100, &Hash([1; 32]), &all)).expect("index");
        assert_eq!(idx.find(&h).expect("read").expect("present").offset, 26);
        let walked: Vec<u64> = idx.walk().map(|r| r.expect("read").1.offset).collect();
        assert_eq!(walked, [26]);
    }

    #[test]
    fn the_fanout_grows_with_the_index() {
        assert_eq!(fan_bits(0), 8);
        assert_eq!(fan_bits(85_000), 12);
        assert_eq!(fan_bits(1_000_000), 15);
        assert_eq!(fan_bits(usize::MAX >> 1), 20);
    }

    #[test]
    fn a_damaged_index_is_refused() {
        let good = encode_idx(8 + 3000 * 18, &Hash([1; 32]), &entries(3000));
        let mut flipped = good.clone();
        flipped[IDX_HEADER + 2500 * IDX_ENTRY + 3] ^= 1;
        assert!(Index::from_bytes(flipped).is_err());
        let mut short = good.clone();
        short.pop();
        assert!(Index::from_bytes(short).is_err());
        let mut unordered = good.clone();
        unordered[IDX_HEADER..IDX_HEADER + 32].fill(255);
        resum(&mut unordered);
        assert!(Index::from_bytes(unordered).is_err());
    }
}

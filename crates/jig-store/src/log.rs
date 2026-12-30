use jig_fs::os::FileExt;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use jig_types::{
    Author, Change, ChangeOp, Dossier, ErrorCode, Hash, JigError, RelPath, TxId, TxKind, TxRecord,
};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::cache::ByteLru;

type Result<T> = std::result::Result<T, JigError>;

const MAGIC: &[u8; 8] = b"JIGLOG\0\0";
const VERSION: u32 = 1;
/// Magic plus format version.
const HEADER_LEN: u64 = 12;
/// Bytes before each payload: length and CRC-32, both little endian.
const FRAME_HEAD: u64 = 8;
/// Largest payload a record may have; larger lengths are treated as damage.
const MAX_PAYLOAD: u64 = 256 * 1024 * 1024;

/// How long opening the log waits for its lock before it answers `Busy`: long enough for a child
/// forked by a killed server to exec and let go of its inherited descriptors.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What recovery did when the log was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Recovery {
    /// Bytes of an incomplete or damaged tail that were cut off.
    pub truncated_bytes: u64,
}

/// Fault injection for the crash tests: the process dies at the named point when `JIG_FAULT` says so.
fn faulted(name: &str) -> bool {
    std::env::var("JIG_FAULT").is_ok_and(|v| v == name)
}

/// Dies at the point `name` when `JIG_FAULT` names it: `name`, or `name#n` for its n-th visit.
pub(crate) fn crash_point(name: &str) {
    static REACHED: AtomicU64 = AtomicU64::new(0);
    let Ok(wanted) = std::env::var("JIG_FAULT") else {
        return;
    };
    let (point, nth) = wanted.split_once('#').unwrap_or((&wanted, "1"));
    if point == name && REACHED.fetch_add(1, Ordering::SeqCst) + 1 == nth.parse().unwrap_or(1) {
        std::process::abort();
    }
}

/// Beside the log while [`TrunkLog::append_all`] writes several records: where their bytes start
/// and end, and their CRC. Opening the log cuts them all off unless every byte is there.
#[derive(Debug, Clone, Copy)]
struct Intent {
    start: u64,
    end: u64,
    crc: u32,
}

impl Intent {
    const LEN: usize = 20;

    fn path(log: &Path) -> PathBuf {
        let mut name = log.as_os_str().to_owned();
        name.push(".group");
        PathBuf::from(name)
    }

    fn read(log: &Path) -> Result<Option<Intent>> {
        let raw = match std::fs::read(Intent::path(log)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let raw: [u8; Intent::LEN] = raw
            .try_into()
            .map_err(|_| JigError::corrupt("the trunk log's group intent is damaged"))?;
        let word = |at: usize| u64::from_le_bytes(std::array::from_fn(|i| raw[at + i]));
        Ok(Some(Intent {
            start: word(0),
            end: word(8),
            crc: u32::from_le_bytes(std::array::from_fn(|i| raw[16 + i])),
        }))
    }

    fn write(&self, log: &Path) -> Result<()> {
        let mut raw = [0u8; Intent::LEN];
        raw[..8].copy_from_slice(&self.start.to_le_bytes());
        raw[8..16].copy_from_slice(&self.end.to_le_bytes());
        raw[16..].copy_from_slice(&self.crc.to_le_bytes());
        jig_fs::write_atomic(
            &Intent::path(log),
            &raw,
            jig_fs::WriteOptions {
                mode: 0o600,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// Where the log really ends, given that it is `len` long: at `start` when the group this
    /// intent announced is not whole.
    fn cut(&self, file: &File, len: u64) -> Result<u64> {
        if len <= self.start {
            return Ok(len);
        }
        if len >= self.end && self.end > self.start {
            let mut bytes = vec![0u8; (self.end - self.start) as usize];
            file.read_exact_at(&mut bytes, self.start)?;
            if crc32fast::hash(&bytes) == self.crc {
                return Ok(len);
            }
        }
        Ok(self.start)
    }
}

/// Removes the intent for good: one left behind would cut off what is appended later.
fn remove_intent(log: &Path) -> Result<()> {
    match std::fs::remove_file(Intent::path(log)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Some(dir) = log.parent() {
        jig_fs::sync_dir(dir)?;
    }
    Ok(())
}

/// The few fields of a record that most requests want, read without building the rest of it.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct TxHead {
    /// Hash of the manifest blob after this transaction.
    pub manifest: Hash,
    /// Commit time, milliseconds since the Unix epoch.
    pub time_unix_ms: u64,
    /// Kind of transaction.
    pub kind: jig_types::TxKind,
}

/// What the indexes of the history take from a record: which paths it touched, not how they were
/// before and after, which is most of what a record weighs.
#[derive(Debug, serde::Deserialize)]
pub struct TxTouched {
    pub id: TxId,
    pub kind: TxKind,
    pub author: TouchedBy,
    pub changes: Vec<TouchedPath>,
    #[serde(default)]
    pub dossier: TouchedLinks,
}

/// The author of a [`TxTouched`].
#[derive(Debug, serde::Deserialize)]
pub struct TouchedBy {
    pub agent: String,
}

/// One change of a [`TxTouched`].
#[derive(Debug, serde::Deserialize)]
pub struct TouchedPath {
    pub path: String,
}

/// The card of a [`TxTouched`].
#[derive(Debug, Default, serde::Deserialize)]
pub struct TouchedLinks {
    #[serde(default)]
    pub links: Vec<jig_types::Link>,
}

/// What the filters of a history search look at in a record: not its changes nor its card.
#[derive(Debug, serde::Deserialize)]
pub struct TxAbout {
    /// Commit time, milliseconds since the Unix epoch.
    pub time_unix_ms: u64,
    pub kind: TxKind,
    pub motive: String,
    pub task: String,
    pub author: Author,
}

/// The keys of a [`TxRecord`].
#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum RecordKey {
    Id,
    Parent,
    Manifest,
    Changes,
    Kind,
    Motive,
    Task,
    Author,
    Folder,
    TimeUnixMs,
    Dossier,
    ByVerifier,
    #[serde(other)]
    Other,
}

#[derive(serde::Deserialize)]
#[serde(field_identifier, rename_all = "lowercase")]
enum ChangeKey {
    Path,
    Op,
    #[serde(other)]
    Other,
}

/// A record whose `changes` hold only the ones whose path `0` accepts, read in one pass: the
/// others are not built.
struct Picked<'p, F>(&'p mut F);
struct PickedList<'p, F>(&'p mut F);
struct PickedChange<'p, F>(&'p mut F);
/// The path of a change: `None` when it is not wanted, and then nothing is copied.
struct PickedPath<'p, F>(&'p mut F);

impl<'de, F: FnMut(&str) -> bool> DeserializeSeed<'de> for Picked<'_, F> {
    type Value = TxRecord;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, F: FnMut(&str) -> bool> Visitor<'de> for Picked<'_, F> {
    type Value = TxRecord;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a record")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let (mut id, mut parent, mut manifest, mut changes) = (None, None, None, None);
        let (mut kind, mut motive, mut task, mut author) = (None, None, None, None);
        let (mut folder, mut time_unix_ms) = (None, None);
        let (mut dossier, mut by_verifier) = (Dossier::default(), false);
        while let Some(key) = map.next_key::<RecordKey>()? {
            match key {
                RecordKey::Id => id = Some(map.next_value()?),
                RecordKey::Parent => parent = Some(map.next_value()?),
                RecordKey::Manifest => manifest = Some(map.next_value()?),
                RecordKey::Changes => {
                    changes = Some(map.next_value_seed(PickedList(&mut *self.0))?);
                }
                RecordKey::Kind => kind = Some(map.next_value()?),
                RecordKey::Motive => motive = Some(map.next_value()?),
                RecordKey::Task => task = Some(map.next_value()?),
                RecordKey::Author => author = Some(map.next_value()?),
                RecordKey::Folder => folder = map.next_value()?,
                RecordKey::TimeUnixMs => time_unix_ms = Some(map.next_value()?),
                RecordKey::Dossier => dossier = map.next_value()?,
                RecordKey::ByVerifier => by_verifier = map.next_value()?,
                RecordKey::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let missing = <A::Error as de::Error>::missing_field;
        Ok(TxRecord {
            id: id.ok_or_else(|| missing("id"))?,
            parent: parent.ok_or_else(|| missing("parent"))?,
            manifest: manifest.ok_or_else(|| missing("manifest"))?,
            changes: changes.ok_or_else(|| missing("changes"))?,
            kind: kind.ok_or_else(|| missing("kind"))?,
            motive: motive.ok_or_else(|| missing("motive"))?,
            task: task.ok_or_else(|| missing("task"))?,
            author: author.ok_or_else(|| missing("author"))?,
            folder,
            time_unix_ms: time_unix_ms.ok_or_else(|| missing("time_unix_ms"))?,
            dossier,
            by_verifier,
        })
    }
}

impl<'de, F: FnMut(&str) -> bool> DeserializeSeed<'de> for PickedList<'_, F> {
    type Value = Vec<Change>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de, F: FnMut(&str) -> bool> Visitor<'de> for PickedList<'_, F> {
    type Value = Vec<Change>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of changes")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut seq: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut kept = Vec::new();
        while let Some(one) = seq.next_element_seed(PickedChange(&mut *self.0))? {
            kept.extend(one);
        }
        Ok(kept)
    }
}

impl<'de, F: FnMut(&str) -> bool> DeserializeSeed<'de> for PickedChange<'_, F> {
    type Value = Option<Change>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de, F: FnMut(&str) -> bool> Visitor<'de> for PickedChange<'_, F> {
    type Value = Option<Change>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a change")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut path: Option<Option<RelPath>> = None;
        let mut op: Option<ChangeOp> = None;
        while let Some(key) = map.next_key::<ChangeKey>()? {
            match key {
                ChangeKey::Path => path = Some(map.next_value_seed(PickedPath(&mut *self.0))?),
                // Written after the path: not built for a path nobody wants.
                ChangeKey::Op if !matches!(path, Some(None)) => op = Some(map.next_value()?),
                ChangeKey::Op | ChangeKey::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        match path.ok_or_else(|| de::Error::missing_field("path"))? {
            Some(path) => {
                let op = op.ok_or_else(|| de::Error::missing_field("op"))?;
                Ok(Some(Change { path, op }))
            }
            None => Ok(None),
        }
    }
}

impl<'de, F: FnMut(&str) -> bool> DeserializeSeed<'de> for PickedPath<'_, F> {
    type Value = Option<RelPath>;
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> std::result::Result<Self::Value, D::Error> {
        d.deserialize_str(self)
    }
}

impl<F: FnMut(&str) -> bool> Visitor<'_> for PickedPath<'_, F> {
    type Value = Option<RelPath>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a path")
    }
    fn visit_str<E: de::Error>(self, path: &str) -> std::result::Result<Self::Value, E> {
        if !(self.0)(path) {
            return Ok(None);
        }
        RelPath::new(path)
            .map(Some)
            .map_err(|e| E::custom(e.message))
    }
}

/// How many records [`TrunkLog::touched_each`] holds at once.
const TOUCH_BATCH: u64 = 1024;
/// The most threads that parse one batch.
const TOUCH_THREADS: usize = 3;

/// Records are kept in runs of this many, which is what enters and leaves the cache.
const ABOUT_RUN: u64 = 256;
/// The ceiling of [`ABOUT`].
const ABOUT_BYTES: u64 = 32 << 20;

struct Run {
    rows: Vec<Option<Arc<TxAbout>>>,
    bytes: u64,
}

/// The [`TxAbout`] already read, by the history of a log and the run of records.
///
/// Ceiling: [`ABOUT_BYTES`] for all trunks together; the run used longest ago leaves first.
/// Emptied: a record never changes while its log keeps its history, and a log takes a new history
/// number when it is opened or [`TrunkLog::replace`]d, dropping what it had; so does closing it (a
/// project deleted, restored or reclaimed is opened again). Runs nobody asks for leave with the rest
/// of the idle memory. It shows nobody anything new: it holds what the records say, unfiltered, and
/// whoever asks applies the reader's permissions to it in each request, as to a record from disk.
static ABOUT: LazyLock<ByteLru<(u64, u64), Run>> = LazyLock::new(|| ByteLru::new(ABOUT_BYTES));

fn new_history() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn forget(history: u64) {
    ABOUT.retain(|(of, _)| *of != history);
}

pub(crate) fn release_unused(after: Duration) -> bool {
    ABOUT.release_unused(after)
}

/// What an entry of [`ABOUT`] takes: the struct, its strings and what the allocator adds to each.
fn weight(about: &TxAbout) -> u64 {
    let author = &about.author;
    let responsible = (author.responsible.as_ref()).map_or(0, |r| {
        r.id.capacity() + r.display.as_ref().map_or(0, String::capacity)
    });
    let text = about.motive.capacity()
        + about.task.capacity()
        + author.agent.capacity()
        + author.model.as_ref().map_or(0, String::capacity)
        + author.human.as_ref().map_or(0, String::capacity)
        + responsible;
    (std::mem::size_of::<TxAbout>() + text + 7 * 16) as u64
}

/// The append-only trunk log: `u32 len | u32 crc32 | JSON payload` per record after a 12-byte header.
#[derive(Debug)]
pub(crate) struct TrunkLog {
    /// Behind a lock only for [`TrunkLog::replace`].
    file: RwLock<File>,
    /// Start offset of record `n + 1` is `offsets[n]`; the vector length is the tip.
    index: RwLock<Index>,
    append_lock: Mutex<()>,
    path: PathBuf,
    /// A failed group write left its intent: nothing is appended until it is gone.
    stale_intent: AtomicBool,
    recovery: Recovery,
    /// The last head read: a record does not change, and the tip's is asked for over and over.
    head: Mutex<Option<(TxId, TxHead)>>,
    /// How many times a whole record has been parsed.
    reads: AtomicU64,
    /// What [`ABOUT`] knows this log's records by.
    history: AtomicU64,
    /// How many times a [`TxAbout`] has been read from disk.
    about_reads: AtomicU64,
    /// How many records [`TrunkLog::touched_each`] has read.
    touched_reads: AtomicU64,
}

impl Drop for TrunkLog {
    fn drop(&mut self) {
        forget(*self.history.get_mut());
    }
}

#[derive(Debug)]
struct Index {
    offsets: Vec<u64>,
    end: u64,
}

fn header_bytes() -> [u8; 12] {
    let mut h = [0u8; 12];
    h[..8].copy_from_slice(MAGIC);
    h[8..].copy_from_slice(&VERSION.to_le_bytes());
    h
}

/// Encodes one framed record.
pub(crate) fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + FRAME_HEAD as usize);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32fast::hash(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Creates a new log file holding only the header, durably.
pub(crate) fn create(path: &Path) -> Result<()> {
    let f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all_at(&header_bytes(), 0)?;
    jig_fs::full_fsync(&f)?;
    if let Some(dir) = path.parent() {
        jig_fs::sync_dir(dir)?;
    }
    Ok(())
}

enum Frame {
    /// A complete frame with a valid CRC.
    Ok { payload: Vec<u8>, next: u64 },
    /// Incomplete, oversized, empty or CRC-mismatching.
    Bad,
}

fn read_frame(r: &mut impl Read, pos: u64, len: u64) -> Result<Frame> {
    if len - pos < FRAME_HEAD {
        return Ok(Frame::Bad);
    }
    let mut head = [0u8; 8];
    r.read_exact(&mut head)?;
    let plen = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as u64;
    let crc = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    if plen == 0 || plen > MAX_PAYLOAD || plen > len - pos - FRAME_HEAD {
        return Ok(Frame::Bad);
    }
    let mut payload = vec![0u8; plen as usize];
    r.read_exact(&mut payload)?;
    if crc32fast::hash(&payload) != crc {
        return Ok(Frame::Bad);
    }
    Ok(Frame::Ok {
        payload,
        next: pos + FRAME_HEAD + plen,
    })
}

/// Whether any offset in `bytes` starts a frame that is complete, has a valid CRC and holds a `TxRecord`.
fn contains_valid_record(bytes: &[u8]) -> bool {
    let n = bytes.len();
    let head = FRAME_HEAD as usize;
    (0..n.saturating_sub(head)).any(|o| {
        if bytes[o + head] != b'{' {
            return false;
        }
        let plen =
            u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]) as usize;
        let crc = u32::from_le_bytes([bytes[o + 4], bytes[o + 5], bytes[o + 6], bytes[o + 7]]);
        let Some(end) = (o + head).checked_add(plen).filter(|&e| e <= n) else {
            return false;
        };
        let payload = &bytes[o + head..end];
        crc32fast::hash(payload) == crc && serde_json::from_slice::<TxRecord>(payload).is_ok()
    })
}

/// A trunk log read without owning it (see [`scan_readonly`]).
#[derive(Debug)]
pub(crate) struct Scan {
    /// The records of the intact prefix, in order.
    pub records: Vec<TxRecord>,
    /// Where the intact prefix ends: the header plus every complete, valid frame.
    pub end: u64,
    /// The length of the file when it was read; bytes after `end` are an incomplete tail.
    pub len: u64,
}

/// Reads a trunk log read-only, without its lock and without changing it, so that a backup can pin a
/// consistent prefix of a log a running server appends to. A torn tail (a frame still being written)
/// is left out: `end < len`. Damage followed by a valid record, a broken id chain or a bad header is
/// `Corrupt`, as in [`TrunkLog::open`]. Unlike `open`, it does not look at the blobs.
pub(crate) fn scan_readonly(path: &Path) -> Result<Scan> {
    let file = File::open(path)?;
    // Before and after the length: a group being written is announced before its first byte.
    let before = Intent::read(path)?;
    let mut len = file.metadata()?.len();
    if let Some(group) = before.or(Intent::read(path)?) {
        len = group.cut(&file, len)?.max(HEADER_LEN.min(len));
    }
    if len < HEADER_LEN {
        return Err(JigError::corrupt("trunk log has a damaged header"));
    }
    let mut have = [0u8; 12];
    file.read_exact_at(&mut have, 0)?;
    if &have[..8] != MAGIC {
        return Err(JigError::corrupt("trunk log has a bad magic number"));
    }
    let version = u32::from_le_bytes([have[8], have[9], have[10], have[11]]);
    if version != VERSION {
        return Err(JigError::corrupt(format!(
            "trunk log has unsupported version {version}"
        )));
    }
    let mut reader = BufReader::with_capacity(1 << 20, &file);
    reader.seek(SeekFrom::Start(HEADER_LEN))?;
    let mut pos = HEADER_LEN;
    let mut records: Vec<TxRecord> = Vec::new();
    while pos < len {
        match read_frame(&mut reader, pos, len)? {
            Frame::Ok { payload, next } => {
                let expected = TxId(records.len() as u64 + 1);
                let record: TxRecord = serde_json::from_slice(&payload).map_err(|e| {
                    JigError::corrupt(format!(
                        "record at offset {pos} has a valid checksum but is not a record: {e}"
                    ))
                })?;
                if record.id != expected || record.parent != TxId(expected.0 - 1) {
                    return Err(JigError::corrupt(format!(
                        "record at offset {pos} is {} (parent {}) but {expected} was expected",
                        record.id, record.parent
                    )));
                }
                records.push(record);
                pos = next;
            }
            Frame::Bad => {
                let mut rest = vec![0u8; (len - pos - 1) as usize];
                file.read_exact_at(&mut rest, pos + 1)?;
                if contains_valid_record(&rest) {
                    return Err(JigError::corrupt(format!(
                        "record after {} at offset {pos} is damaged but later records are valid",
                        TxId(records.len() as u64)
                    )));
                }
                break;
            }
        }
    }
    Ok(Scan {
        records,
        end: pos,
        len,
    })
}

/// The newest records whose manifest is opened and looked into when the log is opened; of the older
/// ones only its presence is asked, so that opening does not read the whole history.
pub(crate) const CHECKED_TAIL: usize = 64;

impl TrunkLog {
    /// Opens the log, runs recovery and takes an exclusive lock on the file.
    ///
    /// An incomplete or damaged tail is truncated. Damage followed by a valid record, a record that
    /// breaks the id chain, or one whose manifest blob is missing is `Corrupt`. `manifest_exists`
    /// is told whether the record is one of the last [`CHECKED_TAIL`], where a torn write could be.
    pub(crate) fn open(
        path: &Path,
        manifest_exists: impl Fn(&Hash, bool) -> bool,
    ) -> Result<TrunkLog> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if !jig_fs::lock_exclusive_within(&file, LOCK_WAIT)? {
            return Err(JigError::new(
                ErrorCode::Busy,
                format!("trunk log {} is open in another process", path.display()),
            )
            .server_path(path));
        }
        let len = file.metadata()?.len();
        let header = header_bytes();
        if len < HEADER_LEN {
            let mut have = vec![0u8; len as usize];
            file.read_exact_at(&mut have, 0)?;
            if have != header[..len as usize] {
                return Err(JigError::corrupt("trunk log has a damaged header"));
            }
            file.set_len(0)?;
            file.write_all_at(&header, 0)?;
            jig_fs::full_fsync(&file)?;
        } else {
            let mut have = [0u8; 12];
            file.read_exact_at(&mut have, 0)?;
            if &have[..8] != MAGIC {
                return Err(JigError::corrupt("trunk log has a bad magic number"));
            }
            let version = u32::from_le_bytes([have[8], have[9], have[10], have[11]]);
            if version != VERSION {
                return Err(JigError::corrupt(format!(
                    "trunk log has unsupported version {version}"
                )));
            }
        }
        let mut len = file.metadata()?.len();
        let mut cut = 0;
        if let Some(group) = Intent::read(path)? {
            let end = group.cut(&file, len)?.max(HEADER_LEN);
            if end < len {
                cut = len - end;
                len = end;
                file.set_len(len)?;
                jig_fs::full_fsync(&file)?;
            }
            remove_intent(path)?;
        }

        let mut reader = BufReader::with_capacity(1 << 20, &file);
        reader.seek(SeekFrom::Start(HEADER_LEN))?;
        let mut pos = HEADER_LEN;
        let mut offsets: Vec<u64> = Vec::new();
        let mut truncated = 0;
        let mut manifests: Vec<Hash> = Vec::new();
        while pos < len {
            match read_frame(&mut reader, pos, len)? {
                Frame::Ok { payload, next } => {
                    let expected = TxId(offsets.len() as u64 + 1);
                    let record: TxRecord = serde_json::from_slice(&payload).map_err(|e| {
                        JigError::corrupt(format!(
                            "record at offset {pos} has a valid checksum but is not a record: {e}"
                        ))
                    })?;
                    if record.id != expected || record.parent != TxId(expected.0 - 1) {
                        return Err(JigError::corrupt(format!(
                            "record at offset {pos} is {} (parent {}) but {expected} was expected",
                            record.id, record.parent
                        )));
                    }
                    manifests.push(record.manifest);
                    offsets.push(pos);
                    pos = next;
                }
                Frame::Bad => {
                    let mut rest = vec![0u8; (len - pos - 1) as usize];
                    file.read_exact_at(&mut rest, pos + 1)?;
                    if contains_valid_record(&rest) {
                        return Err(JigError::corrupt(format!(
                            "record after {} at offset {pos} is damaged but later records are valid",
                            TxId(offsets.len() as u64)
                        )));
                    }
                    truncated = len - pos;
                    break;
                }
            }
        }
        drop(reader);
        let older = manifests.len().saturating_sub(CHECKED_TAIL);
        for (i, manifest) in manifests.iter().enumerate() {
            if !manifest_exists(manifest, i >= older) {
                return Err(JigError::corrupt(format!(
                    "manifest {manifest} of {} is missing",
                    TxId(i as u64 + 1)
                )));
            }
        }
        if truncated > 0 {
            file.set_len(pos)?;
            jig_fs::full_fsync(&file)?;
        }
        Ok(TrunkLog {
            file: RwLock::new(file),
            index: RwLock::new(Index { offsets, end: pos }),
            append_lock: Mutex::new(()),
            path: path.to_path_buf(),
            stale_intent: AtomicBool::new(false),
            recovery: Recovery {
                truncated_bytes: cut + truncated,
            },
            head: Mutex::new(None),
            reads: AtomicU64::new(0),
            history: AtomicU64::new(new_history()),
            about_reads: AtomicU64::new(0),
            touched_reads: AtomicU64::new(0),
        })
    }

    pub(crate) fn recovery(&self) -> Recovery {
        self.recovery
    }

    pub(crate) fn tip(&self) -> TxId {
        TxId(
            self.index
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .offsets
                .len() as u64,
        )
    }

    /// Appends `record` and flushes it with `F_FULLFSYNC` before returning.
    pub(crate) fn append(&self, record: &TxRecord) -> Result<()> {
        self.append_with(record, true)
    }

    /// Flushes everything appended so far (the closing step of a run of unsynced appends).
    pub(crate) fn sync(&self) -> Result<()> {
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        jig_fs::full_fsync(&self.file())?;
        Ok(())
    }

    fn file(&self) -> std::sync::RwLockReadGuard<'_, File> {
        self.file.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Puts a log holding exactly `records` (ids from 1) in the place of this one: a new file
    /// takes its name, so a crash leaves one log or the other, never a mix.
    pub(crate) fn replace(&self, records: &[TxRecord]) -> Result<()> {
        let mut bytes = header_bytes().to_vec();
        let mut offsets = Vec::with_capacity(records.len());
        for (at, record) in records.iter().enumerate() {
            let id = TxId(at as u64 + 1);
            if record.id != id || record.parent != TxId(at as u64) {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!(
                        "{id} was expected, not {} of parent {}",
                        record.id, record.parent
                    ),
                ));
            }
            let payload = serde_json::to_vec(record)?;
            if payload.len() as u64 > MAX_PAYLOAD {
                return Err(JigError::invalid("record is too large"));
            }
            offsets.push(bytes.len() as u64);
            bytes.extend_from_slice(&frame(&payload));
        }
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.stale_intent.load(Ordering::SeqCst) {
            remove_intent(&self.path)?;
            self.stale_intent.store(false, Ordering::SeqCst);
        }
        let mut name = self.path.as_os_str().to_owned();
        name.push(".new");
        let new = PathBuf::from(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&new)?;
        if !jig_fs::lock_exclusive_within(&file, LOCK_WAIT)? {
            return Err(JigError::new(
                ErrorCode::Busy,
                "the new trunk log is in use",
            ));
        }
        file.write_all_at(&bytes, 0)?;
        jig_fs::full_fsync(&file)?;
        let mut ix = self.index.write().unwrap_or_else(|e| e.into_inner());
        std::fs::rename(&new, &self.path)?;
        *self.file.write().unwrap_or_else(|e| e.into_inner()) = file;
        ix.offsets = offsets;
        *self.head.lock().unwrap_or_else(|e| e.into_inner()) = None;
        ix.end = bytes.len() as u64;
        forget(self.history.swap(new_history(), Ordering::SeqCst));
        drop(ix);
        if let Some(dir) = self.path.parent() {
            jig_fs::sync_dir(dir)?;
        }
        Ok(())
    }

    /// Appends `record`; with `durable` it is flushed before returning, without it the caller
    /// flushes later with [`TrunkLog::sync`].
    pub(crate) fn append_with(&self, record: &TxRecord, durable: bool) -> Result<()> {
        self.write_records(std::slice::from_ref(record), durable)
    }

    /// [`TrunkLog::append_with`] without a flush for a run of records, written at once: the same
    /// bytes as one at a time.
    pub(crate) fn append_run_unsynced(&self, records: &[TxRecord]) -> Result<()> {
        self.write_records(records, false)
    }

    /// Appends all of `records` durably or none of them, also when the process dies midway.
    pub(crate) fn append_all(&self, records: &[TxRecord]) -> Result<()> {
        self.write_records(records, true)
    }

    fn write_records(&self, records: &[TxRecord], durable: bool) -> Result<()> {
        let mut framed = Vec::new();
        let mut lengths = Vec::with_capacity(records.len());
        for record in records {
            let payload = serde_json::to_vec(record)?;
            if payload.len() as u64 > MAX_PAYLOAD {
                return Err(JigError::invalid("record is too large"));
            }
            let one = frame(&payload);
            lengths.push(one.len() as u64);
            framed.extend_from_slice(&one);
        }
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.stale_intent.load(Ordering::SeqCst) {
            remove_intent(&self.path)?;
            self.stale_intent.store(false, Ordering::SeqCst);
        }
        let (tip, end) = {
            let ix = self.index.read().unwrap_or_else(|e| e.into_inner());
            (TxId(ix.offsets.len() as u64), ix.end)
        };
        let mut last = tip;
        for record in records {
            if record.id != last.next() || record.parent != last {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!(
                        "trunk tip is {tip}, cannot append {} with parent {}",
                        record.id, record.parent
                    ),
                ));
            }
            last = record.id;
        }
        let file = self.file();
        let group = records.len() > 1;
        if group {
            Intent {
                start: end,
                end: end + framed.len() as u64,
                crc: crc32fast::hash(&framed),
            }
            .write(&self.path)?;
            if faulted("group_intent") {
                std::process::abort();
            }
            if faulted("group_between") {
                let _ = file.write_all_at(&framed[..lengths[0] as usize], end);
                let _ = jig_fs::full_fsync(&file);
                std::process::abort();
            }
        }
        let written = file.write_all_at(&framed, end).and_then(|()| {
            if durable {
                jig_fs::full_fsync(&file)
            } else {
                Ok(())
            }
        });
        if let Err(e) = written {
            let _ = file.set_len(end);
            if group && remove_intent(&self.path).is_err() {
                self.stale_intent.store(true, Ordering::SeqCst);
            }
            return Err(e.into());
        }
        if group {
            if faulted("group_written") {
                std::process::abort();
            }
            // Left behind it cuts nothing: every byte it names is there.
            let _ = remove_intent(&self.path);
        }
        let mut ix = self.index.write().unwrap_or_else(|e| e.into_inner());
        let mut at = end;
        for length in lengths {
            ix.offsets.push(at);
            at += length;
        }
        ix.end = at;
        Ok(())
    }

    pub(crate) fn record(&self, id: TxId) -> Result<TxRecord> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.parsed(id)
    }

    pub(crate) fn record_reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Record `id` whose `changes` hold only the paths `pick` accepts; it is asked about every one.
    pub(crate) fn picked(&self, id: TxId, mut pick: impl FnMut(&str) -> bool) -> Result<TxRecord> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let payload = self.payload(id)?;
        let bad = |e: serde_json::Error| JigError::corrupt(format!("record {id}: {e}"));
        let mut json = serde_json::Deserializer::from_slice(&payload);
        let record = Picked(&mut pick).deserialize(&mut json).map_err(bad)?;
        json.end().map_err(bad)?;
        Ok(record)
    }

    pub(crate) fn head(&self, id: TxId) -> Result<TxHead> {
        let mut kept = self.head.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((of, head)) = *kept
            && of == id
        {
            return Ok(head);
        }
        let head = self.parsed(id)?;
        *kept = Some((id, head));
        Ok(head)
    }

    /// What a search filters record `id` by, from [`ABOUT`] when it was read before.
    pub(crate) fn about(&self, id: TxId) -> Result<Arc<TxAbout>> {
        let Some(at) = id.0.checked_sub(1) else {
            return self.parsed(id).map(Arc::new);
        };
        let key = (self.history.load(Ordering::SeqCst), at / ABOUT_RUN);
        let slot = (at % ABOUT_RUN) as usize;
        let run = ABOUT.get(&key);
        if let Some(about) = run.as_ref().and_then(|run| run.rows[slot].clone()) {
            return Ok(about);
        }
        let about: Arc<TxAbout> = Arc::new(self.parsed(id)?);
        self.about_reads.fetch_add(1, Ordering::Relaxed);
        // Two requests filling one run at once may lose a row: it is read again later.
        let (mut rows, bytes) = match &run {
            Some(run) => (run.rows.clone(), run.bytes),
            None => (vec![None; ABOUT_RUN as usize], ABOUT_RUN * 8 + 128),
        };
        rows[slot] = Some(Arc::clone(&about));
        let bytes = bytes + weight(&about);
        ABOUT.insert(key, Arc::new(Run { rows, bytes }), bytes);
        Ok(about)
    }

    pub(crate) fn about_reads(&self) -> u64 {
        self.about_reads.load(Ordering::Relaxed)
    }

    /// Record `id`, as much of it as `T` asks for.
    fn parsed<T: serde::de::DeserializeOwned>(&self, id: TxId) -> Result<T> {
        serde_json::from_slice(&self.payload(id)?)
            .map_err(|e| JigError::corrupt(format!("record {id}: {e}")))
    }

    /// The bytes of record `id`, checked against their checksum.
    fn payload(&self, id: TxId) -> Result<Vec<u8>> {
        // The offset and the file it is of are taken together.
        let (offset, file) = {
            let ix = self.index.read().unwrap_or_else(|e| e.into_inner());
            match id.0.checked_sub(1).and_then(|i| ix.offsets.get(i as usize)) {
                Some(&o) => (o, self.file()),
                None => {
                    return Err(JigError::not_found(format!(
                        "{id} is not in the trunk (tip is @{})",
                        ix.offsets.len()
                    )));
                }
            }
        };
        let mut head = [0u8; 8];
        file.read_exact_at(&mut head, offset)?;
        let plen = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let crc = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        if plen as u64 > MAX_PAYLOAD {
            return Err(JigError::corrupt(format!(
                "record {id} has an impossible length"
            )));
        }
        let mut payload = vec![0u8; plen];
        file.read_exact_at(&mut payload, offset + FRAME_HEAD)?;
        if crc32fast::hash(&payload) != crc {
            return Err(JigError::corrupt(format!("record {id} fails its checksum")));
        }
        Ok(payload)
    }

    pub(crate) fn records(&self, range: impl RangeBounds<u64>) -> Result<Vec<TxRecord>> {
        self.within(range).map(|i| self.record(TxId(i))).collect()
    }

    pub(crate) fn touched(&self, range: impl RangeBounds<u64>) -> Result<Vec<TxTouched>> {
        self.within(range).map(|i| self.parsed(TxId(i))).collect()
    }

    /// [`TrunkLog::touched`] handed over one at a time, in order: only one batch is held, and a
    /// few threads parse a long one.
    pub(crate) fn touched_each(
        &self,
        range: impl RangeBounds<u64>,
        mut each: impl FnMut(TxTouched),
    ) -> Result<()> {
        let range = self.within(range);
        let (mut from, end) = (*range.start(), *range.end());
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(TOUCH_THREADS) as u64;
        let read = |from: u64, to: u64| -> Result<Vec<TxTouched>> {
            (from..=to)
                .map(|i| {
                    self.touched_reads.fetch_add(1, Ordering::Relaxed);
                    self.parsed(TxId(i))
                })
                .collect()
        };
        while from <= end {
            let to = end.min(from.saturating_add(TOUCH_BATCH - 1));
            let count = to - from + 1;
            let parts = if threads < 2 || count < TOUCH_BATCH / 4 {
                vec![read(from, to)]
            } else {
                let share = count.div_ceil(threads);
                let read = &read;
                std::thread::scope(|scope| {
                    let running: Vec<_> = (0..threads)
                        .map(|n| {
                            let first = from + n * share;
                            scope.spawn(move || read(first, to.min(first + share - 1)))
                        })
                        .collect();
                    running
                        .into_iter()
                        .map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                        .collect::<Vec<_>>()
                })
            };
            for part in parts {
                part?.into_iter().for_each(&mut each);
            }
            from = to + 1;
        }
        Ok(())
    }

    pub(crate) fn touched_reads(&self) -> u64 {
        self.touched_reads.load(Ordering::Relaxed)
    }

    /// The ids of `range` that exist.
    fn within(&self, range: impl RangeBounds<u64>) -> std::ops::RangeInclusive<u64> {
        let tip = self.tip().0;
        let start = match range.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s.saturating_add(1),
            Bound::Unbounded => 1,
        }
        .max(1);
        let end = match range.end_bound() {
            Bound::Included(&e) => e,
            Bound::Excluded(&e) => e.saturating_sub(1),
            Bound::Unbounded => tip,
        }
        .min(tip);
        start..=end
    }
}

#[cfg(test)]
mod picked_tests {
    use super::*;

    fn record(n: u64) -> TxRecord {
        let e = jig_types::Entry {
            kind: jig_types::EntryKind::File { executable: false },
            hash: Hash([1; 32]),
            size: 3,
            mode: None,
        };
        let path = |p: String| RelPath::new(&p).unwrap();
        TxRecord {
            id: TxId(n),
            parent: TxId(n - 1),
            manifest: Hash([7; 32]),
            changes: vec![
                Change {
                    path: path(format!("a/{n}")),
                    op: ChangeOp::Add(e),
                },
                Change {
                    path: path("quote\"d \u{f1}".into()),
                    op: ChangeOp::Modify { from: e, to: e },
                },
                Change {
                    path: path("z".into()),
                    op: ChangeOp::Delete(e),
                },
            ],
            kind: TxKind::Land,
            motive: format!("m{n}"),
            task: "t".into(),
            author: Author {
                agent: "a".into(),
                model: None,
                human: Some("h".into()),
                responsible: None,
            },
            folder: None,
            time_unix_ms: n,
            dossier: Default::default(),
            by_verifier: n.is_multiple_of(2),
        }
    }

    #[test]
    fn a_picked_record_and_the_walk_of_paths_say_what_the_whole_records_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        create(&path).unwrap();
        let log = TrunkLog::open(&path, |_, _| true).unwrap();
        // More than one batch, the last one short.
        let all: Vec<TxRecord> = (1..=TOUCH_BATCH + 300).map(record).collect();
        log.append_all(&all).unwrap();
        for wanted in ["quote\"d \u{f1}", "z", "a/2", "nothing"] {
            let mut asked = Vec::new();
            let got = log
                .picked(TxId(2), |p| {
                    asked.push(p.to_string());
                    p == wanted
                })
                .unwrap();
            let mut want = all[1].clone();
            want.changes.retain(|c| c.path.as_str() == wanted);
            assert_eq!(got, want);
            assert_eq!(asked, ["a/2", "quote\"d \u{f1}", "z"]);
        }
        let mut walked = Vec::new();
        log.touched_each(2.., |r| {
            walked.push((
                r.id,
                r.changes.into_iter().map(|c| c.path).collect::<Vec<_>>(),
            ));
        })
        .unwrap();
        let want: Vec<(TxId, Vec<String>)> = all[1..]
            .iter()
            .map(|r| {
                let paths = r.changes.iter().map(|c| c.path.as_str().to_string());
                (r.id, paths.collect())
            })
            .collect();
        assert_eq!(walked, want);
        assert_eq!(log.touched_reads(), all.len() as u64 - 1);
    }
}

#[cfg(test)]
mod about_tests {
    use super::*;

    fn record(n: u64, motive: &str) -> TxRecord {
        serde_json::from_value(serde_json::json!({
            "id": n, "parent": n - 1, "manifest": Hash([7; 32]), "changes": [],
            "kind": {"type": "land"}, "motive": motive, "task": "t",
            "author": {"agent": "a", "model": null, "human": "h"},
            "folder": null, "time_unix_ms": n,
        }))
        .unwrap()
    }

    #[test]
    fn read_once_until_the_history_is_replaced_or_the_log_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        create(&path).unwrap();
        let log = TrunkLog::open(&path, |_, _| true).unwrap();
        let all: Vec<TxRecord> = (1..=600).map(|n| record(n, &format!("m{n}"))).collect();
        log.append_all(&all[..599]).unwrap();
        for _ in 0..2 {
            for r in &all[..599] {
                let about = log.about(r.id).unwrap();
                assert_eq!(
                    (
                        &about.motive,
                        &about.task,
                        &about.author,
                        about.time_unix_ms
                    ),
                    (&r.motive, &r.task, &r.author, r.time_unix_ms)
                );
                assert_eq!(about.kind, r.kind);
            }
        }
        assert_eq!(log.about_reads(), 599);
        assert!(log.about(TxId(0)).is_err() && log.about(TxId(600)).is_err());
        // The trunk grows: only the new one is read.
        log.append(&all[599]).unwrap();
        assert_eq!(log.about(TxId(600)).unwrap().motive, "m600");
        assert_eq!(log.about(TxId(1)).unwrap().motive, "m1");
        assert_eq!(log.about_reads(), 600);
        // Rewritten and shorter: nothing of before is served.
        log.replace(&[record(1, "other")]).unwrap();
        assert_eq!(log.about(TxId(1)).unwrap().motive, "other");
        assert!(log.about(TxId(2)).is_err());
        let history = log.history.load(Ordering::SeqCst);
        assert!(ABOUT.get(&(history, 0)).is_some());
        drop(log);
        assert!(ABOUT.get(&(history, 0)).is_none());
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    #[test]
    fn a_group_that_is_not_all_there_is_cut_from_its_first_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let group = b"two frames of a group";
        let intent = Intent {
            start: 4,
            end: 4 + group.len() as u64,
            crc: crc32fast::hash(group),
        };
        let on_disk = |tail: &[u8]| {
            std::fs::write(&path, [b"head", tail].concat()).unwrap();
            let file = File::open(&path).unwrap();
            intent.cut(&file, 4 + tail.len() as u64).unwrap()
        };
        assert_eq!(on_disk(group), intent.end);
        assert_eq!(on_disk(&group[..5]), 4);
        // A power cut may keep the last pages and lose the first ones.
        let mut hole = group.to_vec();
        hole[..6].fill(0);
        assert_eq!(on_disk(&hole), 4);
        assert_eq!(on_disk(b""), 4);
        intent.write(&path).unwrap();
        assert_eq!(Intent::read(&path).unwrap().unwrap().end, intent.end);
        remove_intent(&path).unwrap();
        assert!(Intent::read(&path).unwrap().is_none());
    }
}

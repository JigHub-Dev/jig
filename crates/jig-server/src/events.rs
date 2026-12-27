//! The event diary of a project (petition P4.1): an append-only, durable list of what happens (a
//! `land` queued, entered or refused, a folder started or released, an approval, a verification, a
//! revert, a note), each with a `seq` that only grows, so a client can resume after a reconnection
//! without losing or repeating anything.
//!
//! The diary is `<store>/events/events.log`, one JSON object per line. It keeps between
//! [`RETAIN`] and twice that many events: when the file is full it becomes `events.log.1` and the
//! older generation is dropped. A cursor older than what is kept answers `Gone` with the head to
//! resynchronise from. The last `seq` is recovered from the files at open, so a restart or a
//! `kill -9` keeps the cursors valid; a line cut short by a crash is trimmed.
//!
//! An append tells whoever waits for news which diary it is for (see [`news`]). A diary nobody has read for a
//! while lets its events go from memory and reads them again from its files when asked.

// lang:file

use jig_fs::os::FileExt;
use jig_fs::os::OpenOptionsExt;
use jig_fs::os::UnixStream;
use jig_fs::os::{AsRawFd, RawFd};
use jig_types::{msg, tr};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::util::{Result, lock, now_ms};

/// Events one generation of the diary holds before it rotates.
pub const RETAIN: usize = 25_000;
/// The longest `wait_ms` a read may ask for.
pub const MAX_WAIT_MS: u64 = 30_000;
/// The most events one read returns.
pub const MAX_PAGE: usize = 1000;
/// Default page size.
pub const DEFAULT_PAGE: usize = 200;
/// The most bytes one event takes; a longer one is cut.
const MAX_EVENT_BYTES: usize = 16 << 10;
/// The most bytes one generation of the diary holds before it rotates.
const MAX_FILE_BYTES: usize = 16 << 20;
/// The most bytes of events one read returns (at least one event).
const MAX_PAGE_BYTES: usize = 4 << 20;
/// At most one `folder_photo` per folder in this window.
const PHOTO_COALESCE: Duration = Duration::from_secs(1);

/// The diary of one project.
#[derive(Debug)]
pub struct EventLog {
    project: String,
    /// The key of the trunk's instance: what its news say.
    instance: Arc<str>,
    path: PathBuf,
    /// The trunk the diary belongs to (P1); every event says it.
    trunk: String,
    retain: usize,
    /// Which diary this is: kept beside it, and new when the diary starts empty. A `seq` only means
    /// something within one epoch.
    epoch: String,
    /// The stamp at which this diary was first opened: a reader from before it has not seen it.
    born: u64,
    /// The stamp at which events somebody counted on were found lost (0: never).
    lost: u64,
    /// The highest `seq` a reader has been given, on disk before it is: a diary that comes back
    /// ending before it has lost events somebody already counts on.
    handed: Mutex<u64>,
    inner: Mutex<Inner>,
    news: Condvar,
}

#[derive(Debug)]
struct Inner {
    file: Option<File>,
    lines_in_file: usize,
    bytes_in_file: usize,
    next_seq: u64,
    ring: VecDeque<Kept>,
    /// The bytes of the lines of `ring`.
    ring_bytes: usize,
    photos: HashMap<String, Instant>,
    /// The events are only in the files: `ring` was let go.
    cold: bool,
    /// Some event did not reach the files, so `ring` is its only copy and stays.
    unsaved: bool,
    /// The stamp of the newest event.
    newest: u64,
    /// When `ring` was last read.
    used: Instant,
}

/// An event as kept in memory: its line. A parsed one takes several times as much, so it is parsed
/// only to be served.
#[derive(Debug)]
struct Kept {
    seq: u64,
    stamp: u64,
    line: Box<str>,
}

impl Kept {
    /// `event`, brought within [`MAX_EVENT_BYTES`].
    fn new(mut event: Value) -> Kept {
        bound(&mut event);
        Kept {
            seq: event["seq"].as_u64().unwrap_or(0),
            stamp: stamp_of(&event),
            line: event.to_string().into_boxed_str(),
        }
    }
}

fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or_default()
}

/// What a read answers.
#[derive(Debug)]
pub struct Page {
    pub events: Vec<Value>,
    /// The `seq` to pass as `after` next time.
    pub cursor: u64,
    /// The newest `seq` the diary has.
    pub head: u64,
    /// The oldest `seq` it still keeps (`head + 1` when it is empty).
    pub oldest: u64,
    /// More events wait beyond this page.
    pub more: bool,
}

/// How often a wait that can be given up looks whether it was.
const LEAVE_CHECK: Duration = Duration::from_millis(100);

/// Set when the client a wait is for goes away. Only the wait for events looks at it: it changes
/// nothing, so it can stop half way.
#[derive(Debug, Clone, Default)]
pub struct Leave(Arc<AtomicBool>, Option<RawFd>);

thread_local! {
    static LEAVE: RefCell<Option<Leave>> = const { RefCell::new(None) };
}

/// What [`EventLog::since`] finds.
pub struct Since {
    /// Each with its stamp, oldest first.
    pub events: Vec<(u64, Value)>,
    /// More wait before `below`.
    pub more: bool,
    /// The stamp of the newest event the diary has, past `below` or not.
    pub newest: u64,
    pub head: u64,
    pub born: u64,
    pub lost: u64,
    /// When older events have been dropped, the stamp of the oldest kept.
    pub dropped_before: Option<u64>,
    /// The files could not be read back: ask again, nothing past `after` may be taken as seen.
    pub unread: bool,
}

/// The newest stamp given out or read from a diary.
static LAST_STAMP: AtomicU64 = AtomicU64::new(0);

/// A number that orders the events of every diary of this server: microseconds since the epoch,
/// never the same twice and never going back.
pub fn stamp() -> u64 {
    let now = now_ms().saturating_mul(1000);
    let mut last = LAST_STAMP.load(Ordering::SeqCst);
    loop {
        let next = now.max(last + 1);
        match LAST_STAMP.compare_exchange(last, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(other) => last = other,
        }
    }
}

/// The news a reader may be behind on before some are lost to it.
pub const NEWS_BUFFER: usize = 1024;

/// The instance each append is for, and an empty name for a deletion.
static NEWS: LazyLock<broadcast::Sender<Arc<str>>> =
    LazyLock::new(|| broadcast::channel(NEWS_BUFFER).0);

/// What is appended from now on, by instance. Telling never waits for a reader: one that falls more
/// than [`NEWS_BUFFER`] behind is told that it lagged, and has to look at every diary.
pub fn news() -> broadcast::Receiver<Arc<str>> {
    NEWS.subscribe()
}

fn tell(instance: Arc<str>) {
    // Nobody listening is not a failure.
    let _ = NEWS.send(instance);
}

/// Held while a deletion is stamped and written.
static DELETING: Mutex<()> = Mutex::new(());
/// The deletions written so far.
static DELETIONS: AtomicU64 = AtomicU64::new(0);

/// How many deletions have been written. Every one stamped before this call is among them.
pub fn deletions() -> u64 {
    let _written = lock(&DELETING);
    DELETIONS.load(Ordering::SeqCst)
}

/// The stamp of an event; one written before there were stamps goes by its time.
fn stamp_of(event: &Value) -> u64 {
    event["stamp"]
        .as_u64()
        .unwrap_or_else(|| event["time_unix_ms"].as_u64().unwrap_or(0) * 1000)
}

/// The most deleted diaries remembered.
pub const DELETED_KEPT: usize = 1000;
const DELETED_LOG: &str = "deleted-diaries.log";

impl crate::server::Server {
    /// Remembers that these diaries are gone, so that a reader from before is told.
    pub(crate) fn record_deleted<'a>(&self, instances: impl Iterator<Item = &'a str>) {
        let writing = lock(&DELETING);
        let mut all = self.deleted_diaries();
        all.extend(instances.map(|name| (stamp(), name.to_string())));
        let text: String = all
            .iter()
            .skip(all.len().saturating_sub(DELETED_KEPT))
            .map(|(at, name)| format!("{at} {name}\n"))
            .collect();
        let path = self.home.join(DELETED_LOG);
        let _ = jig_fs::write_atomic(&path, text.as_bytes(), jig_fs::WriteOptions::default());
        DELETIONS.fetch_add(1, Ordering::SeqCst);
        drop(writing);
        tell("".into());
    }

    /// The diaries of deleted projects, oldest first, with the stamp of each deletion.
    pub fn deleted_diaries(&self) -> Vec<(u64, String)> {
        std::fs::read_to_string(self.home.join(DELETED_LOG))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (at, name) = line.split_once(' ')?;
                Some((at.parse().ok()?, name.to_string()))
            })
            .collect()
    }
}

/// Sets its [`Leave`] when dropped.
pub struct Gone(Leave);

impl Drop for Gone {
    fn drop(&mut self) {
        (self.0).0.store(true, Ordering::Relaxed);
    }
}

impl Leave {
    /// The one a transport sets once its client has left.
    pub fn from_flag(flag: Arc<AtomicBool>) -> Leave {
        Leave(flag, None)
    }

    /// The one of a local client: gone once its end of `stream` is closed. `stream` outlives the
    /// work run [`Leave::during`].
    pub(crate) fn from_socket(stream: &UnixStream) -> Leave {
        Leave(Arc::default(), Some(stream.as_raw_fd()))
    }

    /// To be kept by whatever lasts as long as the client is there.
    pub fn on_drop(&self) -> Gone {
        Gone(self.clone())
    }

    pub fn left(&self) -> bool {
        self.0.load(Ordering::Relaxed) || self.1.is_some_and(jig_fs::hung_up)
    }

    /// Runs `work` on this thread; the waits for events in it end once the client has left.
    pub fn during<T>(&self, work: impl FnOnce() -> T) -> T {
        /// Clears the thread even if `work` panics: threads are reused.
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                LEAVE.set(None);
            }
        }
        LEAVE.set(Some(self.clone()));
        let _clear = Clear;
        work()
    }
}

pub(crate) fn left() -> bool {
    LEAVE.with_borrow(|l| l.as_ref().is_some_and(Leave::left))
}

impl EventLog {
    /// Opens (creating) the diary in `store_dir`. A diary that cannot be written still serves from
    /// memory: events are an aid, never a reason to fail an operation.
    pub fn open(store_dir: &Path, project: &str) -> EventLog {
        Self::open_with(store_dir, project, RETAIN)
    }

    /// The same diary, marked as the one of `trunk`.
    pub(crate) fn on_trunk(mut self, trunk: &str) -> EventLog {
        self.trunk = trunk.to_string();
        self.instance = crate::trunks::instance_key(&self.project, trunk).into();
        self
    }

    pub(crate) fn open_with(store_dir: &Path, project: &str, retain: usize) -> EventLog {
        let dir = store_dir.join("events");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("events.log");
        let mut ring = VecDeque::new();
        load_into(&rotated(&path), &mut ring);
        let damaged = load_into(&path, &mut ring);
        if let Some(newest) = ring.back() {
            LAST_STAMP.fetch_max(newest.stamp, Ordering::SeqCst);
        }
        let next_seq = ring.back().map_or(0, |e| e.seq) + 1;
        let lines_in_file = count_lines(&path);
        let handed_path = dir.join("handed");
        // A mark that cannot be read says nothing: taken as one the diary does not reach.
        let handed = match std::fs::read_to_string(&handed_path) {
            Ok(text) => text.trim().parse().unwrap_or(u64::MAX),
            Err(_) => 0,
        };
        let went_back = handed >= next_seq;
        let (epoch, born, lost) = epoch_of(&dir, damaged || went_back);
        let handed = if went_back {
            // Said once, by the new epoch.
            write_handed(&dir, next_seq - 1);
            next_seq - 1
        } else {
            handed
        };
        let file = appendable(&path);
        let bytes_in_file = std::fs::metadata(&path).map_or(0, |m| m.len() as usize);
        let mut inner = Inner {
            file,
            lines_in_file,
            bytes_in_file,
            next_seq,
            ring_bytes: ring.iter().map(|e| e.line.len()).sum(),
            newest: ring.back().map_or(0, |e| e.stamp),
            ring,
            photos: HashMap::new(),
            cold: false,
            unsaved: false,
            used: Instant::now(),
        };
        inner.trim(retain.max(1));
        EventLog {
            project: project.to_string(),
            instance: project.into(),
            trunk: jig_types::trunk::PRINCIPAL.to_string(),
            path,
            retain: retain.max(1),
            epoch,
            born,
            lost,
            handed: Mutex::new(handed),
            inner: Mutex::new(inner),
            news: Condvar::new(),
        }
    }

    /// Appends an event of `kind` with the fields of `data` (an object) and returns its `seq`.
    pub fn emit(&self, kind: &str, data: Value) -> u64 {
        let mut inner = lock(&self.inner);
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let mut event = json!({
            "seq": seq,
            "time_unix_ms": now_ms(),
            "project": self.project,
            "trunk": self.trunk,
            "type": kind,
        });
        if let Value::Object(fields) = data {
            for (k, v) in fields {
                event[k] = v;
            }
        }
        // Told before the stamp is taken: whoever takes a stamp and then reads the news has been
        // told of every event before it.
        tell(Arc::clone(&self.instance));
        // Inside the lock: whoever takes a stamp and then this lock sees every event before it.
        let at = stamp();
        event["stamp"] = json!(at);
        let kept = Kept::new(event);
        let mut line = kept.line.as_bytes().to_vec();
        line.push(b'\n');
        if inner.lines_in_file >= self.retain || inner.bytes_in_file + line.len() > MAX_FILE_BYTES {
            self.rotate(&mut inner);
        }
        // One write per line: a crash leaves at most one partial last line, trimmed at open. One
        // that failed midway (a full disk) is closed before the next, which would be lost with it.
        let written = inner.append(&line);
        if !written {
            inner.unsaved = true;
            // Its only copy is in memory, after the ones before it.
            if !inner.warm(&self.path, self.retain, seq - 1) {
                inner.cold = false;
            }
        }
        inner.newest = at;
        if !inner.cold {
            inner.ring_bytes += kept.line.len();
            inner.ring.push_back(kept);
            inner.trim(self.retain);
        }
        drop(inner);
        self.news.notify_all();
        seq
    }

    /// Like [`EventLog::emit`] for `folder_photo`, at most once per folder and second.
    pub fn emit_photo(&self, folder: &str, data: Value) {
        {
            let mut inner = lock(&self.inner);
            let now = Instant::now();
            if inner
                .photos
                .get(folder)
                .is_some_and(|t| now.duration_since(*t) < PHOTO_COALESCE)
            {
                return;
            }
            inner.photos.insert(folder.to_string(), now);
            if inner.photos.len() > 256 {
                inner
                    .photos
                    .retain(|_, t| now.duration_since(*t) < PHOTO_COALESCE);
            }
        }
        self.emit("folder_photo", data);
    }

    fn rotate(&self, inner: &mut Inner) {
        let old = rotated(&self.path);
        if std::fs::rename(&self.path, &old).is_err() {
            return;
        }
        inner.file = appendable(&self.path);
        inner.lines_in_file = 0;
        inner.bytes_in_file = 0;
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Lets the events go from memory when nobody has read them for `after`; they are read again
    /// from the files when asked. Says whether anything left.
    pub(crate) fn release(&self, after: Duration) -> bool {
        let mut inner = lock(&self.inner);
        if inner.unsaved || inner.ring.is_empty() || inner.used.elapsed() < after {
            return false;
        }
        inner.ring = VecDeque::new();
        inner.ring_bytes = 0;
        inner.cold = true;
        true
    }

    /// How many events are in memory.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        lock(&self.inner).ring.len()
    }

    /// The events with a stamp after `after` and before `below`, at most `limit`.
    pub fn since(&self, after: u64, below: u64, limit: usize) -> Since {
        let mut inner = lock(&self.inner);
        let head = inner.next_seq - 1;
        // Nothing newer: the files stay unread.
        let quiet = inner.newest <= after;
        let unread = !quiet && !inner.warm(&self.path, self.retain, head);
        if quiet || unread {
            return Since {
                events: Vec::new(),
                more: false,
                newest: inner.newest,
                head,
                born: self.born,
                lost: self.lost,
                dropped_before: None,
                unread,
            };
        }
        inner.used = Instant::now();
        let start = inner.ring.partition_point(|e| e.stamp <= after);
        let mut waiting = inner
            .ring
            .iter()
            .skip(start)
            .take_while(|e| e.stamp < below)
            .peekable();
        let mut lines: Vec<(u64, u64, Box<str>)> = Vec::new();
        let mut bytes = 0;
        // A page does not end inside a stamp: events written before there were stamps share the
        // one of their millisecond, and the cursor could not tell them apart.
        while let Some(e) = waiting.next_if(|e| {
            (lines.len() < limit && bytes < MAX_PAGE_BYTES)
                || lines.last().is_some_and(|(at, ..)| *at == e.stamp)
        }) {
            bytes += e.line.len();
            lines.push((e.stamp, e.seq, e.line.clone()));
        }
        let more = waiting.peek().is_some();
        let oldest = inner.ring.front();
        let dropped_before = oldest.filter(|e| e.seq > 1).map(|e| e.stamp);
        let newest = inner.newest;
        drop(inner);
        if let Some((_, seq, _)) = lines.last() {
            self.hand_out(*seq);
        }
        let events = lines.iter().map(|(at, _, l)| (*at, parse(l))).collect();
        Since {
            events,
            more,
            newest,
            head,
            born: self.born,
            lost: self.lost,
            dropped_before,
            unread: false,
        }
    }

    /// [`EventLog::head`] for a reader that will resume from it.
    pub fn head_for_reader(&self) -> u64 {
        let head = self.head();
        self.hand_out(head);
        head
    }

    /// Records, durably, that a reader now counts on everything up to `seq`.
    fn hand_out(&self, seq: u64) {
        let mut handed = lock(&self.handed);
        if seq > *handed
            && let Some(dir) = self.path.parent()
        {
            write_handed(dir, seq);
            *handed = seq;
        }
    }

    /// The newest `seq` (0 when nothing was ever written).
    pub fn head(&self) -> u64 {
        lock(&self.inner).next_seq - 1
    }

    /// Events with `seq > after`, at most `limit`; with `wait_ms` waits (up to [`MAX_WAIT_MS`]) for
    /// the first one when there are none yet. `Gone` when `after` is older than what the diary
    /// keeps, or newer than its head (the diary was reset).
    pub fn read(&self, after: u64, limit: usize, wait_ms: u64) -> Result<Page> {
        let limit = limit.clamp(1, MAX_PAGE);
        let deadline = Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS));
        let mut inner = lock(&self.inner);
        loop {
            let head = inner.next_seq - 1;
            if !inner.warm(&self.path, self.retain, head) {
                return Err(JigError::new(
                    ErrorCode::Unavailable,
                    msg!(
                        es: "el diario no se puede leer ahora: repite la misma petición",
                        en: "the journal cannot be read right now: repeat the same request"
                    )
                    .get(),
                ));
            }
            inner.used = Instant::now();
            let oldest = inner.ring.front().map_or(head + 1, |e| e.seq);
            if after > head || after + 1 < oldest {
                return Err(JigError::new(
                    ErrorCode::Gone,
                    tr!(
                            es: "el cursor {after} ya no sirve: el diario va de {oldest} a {head}; vuelve a leer el estado y sigue desde {head}",
                            en: "cursor {after} is no longer valid: the journal goes from {oldest} to {head}; read the state again and continue from {head}"
                    ),
                )
                .with_details(json!({
                    "reason": if after > head { "cursor_ahead" } else { "cursor_expired" },
                    "oldest": oldest,
                    "resync_from": {"seq": head},
                })));
            }
            // `ring` is ordered by seq: skip to the first one past `after`.
            let skip = (after + 1).saturating_sub(oldest) as usize;
            let mut bytes = 0;
            let fits = inner.ring.iter().skip(skip).take(limit).take_while(|e| {
                bytes += e.line.len();
                bytes <= MAX_PAGE_BYTES || bytes == e.line.len()
            });
            let lines: Vec<(u64, Box<str>)> = fits.map(|e| (e.seq, e.line.clone())).collect();
            let now = Instant::now();
            if !lines.is_empty() || now >= deadline {
                let cursor = lines.last().map_or(after, |(seq, _)| *seq);
                drop(inner);
                let events = lines.iter().map(|(_, l)| parse(l)).collect();
                self.hand_out(cursor);
                return Ok(Page {
                    more: cursor < head,
                    events,
                    cursor,
                    head,
                    oldest,
                });
            }
            if left() {
                return Ok(Page {
                    more: false,
                    events: Vec::new(),
                    cursor: after,
                    head,
                    oldest,
                });
            }
            let mut slice = deadline - now;
            if LEAVE.with_borrow(Option::is_some) {
                slice = slice.min(LEAVE_CHECK);
            }
            inner = self
                .news
                .wait_timeout(inner, slice)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Inner {
    /// Reads `ring` again from the files if it was let go. `false`, and still cold, when they do
    /// not reach `head`.
    fn warm(&mut self, path: &Path, retain: usize, head: u64) -> bool {
        if !self.cold {
            return true;
        }
        let mut ring = VecDeque::new();
        load_into(&rotated(path), &mut ring);
        load_into(path, &mut ring);
        // A later line is the one an append could not finish: the caller has it.
        if ring.back().map_or(0, |e| e.seq) != head {
            return false;
        }
        self.ring_bytes = ring.iter().map(|e| e.line.len()).sum();
        self.ring = ring;
        self.cold = false;
        self.trim(retain);
        true
    }

    /// Writes `line` at the end of the file, on a line of its own: what is there and was not
    /// written whole by this diary stays, closed, as a line nobody reads.
    fn append(&mut self, line: &[u8]) -> bool {
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        let len = file
            .metadata()
            .map_or(self.bytes_in_file, |m| m.len() as usize);
        if len != self.bytes_in_file {
            let mut last = *b"\n";
            let torn = len > 0 && file.read_exact_at(&mut last, len as u64 - 1).is_ok();
            if torn && last[0] != b'\n' {
                if file.write_all(b"\n").is_err() {
                    return false;
                }
                self.lines_in_file += 1;
                self.bytes_in_file = len + 1;
            } else {
                self.bytes_in_file = len;
            }
        }
        if file.write_all(line).is_err() {
            return false;
        }
        self.lines_in_file += 1;
        self.bytes_in_file += line.len();
        true
    }

    /// Keeps at most two generations in memory, by number and by bytes.
    fn trim(&mut self, retain: usize) {
        while self.ring.len() > retain * 2 || self.ring_bytes > 2 * MAX_FILE_BYTES {
            if let Some(old) = self.ring.pop_front() {
                self.ring_bytes -= old.line.len();
            }
        }
    }
}

/// The live file of a diary, open to add to it and to look at its end.
fn appendable(path: &Path) -> Option<std::fs::File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .ok()
}

/// `text` cut to at most `max` bytes, on a character boundary.
pub fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let end = (0..=max).rev().find(|i| text.is_char_boundary(*i));
        text.truncate(end.unwrap_or(0));
    }
    text
}

/// Cuts long texts and lists, whatever their depth.
fn shorten(value: &mut Value) {
    match value {
        Value::String(s) => *s = cut(std::mem::take(s), 1024),
        Value::Array(list) => {
            list.truncate(20);
            list.iter_mut().for_each(shorten);
        }
        Value::Object(map) => map.values_mut().for_each(shorten),
        _ => {}
    }
}

/// Brings an event within [`MAX_EVENT_BYTES`], marking it `truncated`.
fn bound(event: &mut Value) {
    if event.to_string().len() <= MAX_EVENT_BYTES {
        return;
    }
    shorten(event);
    event["truncated"] = json!(true);
    if event.to_string().len() > MAX_EVENT_BYTES
        && let Value::Object(map) = event
    {
        const HEAD: [&str; 7] = [
            "seq",
            "time_unix_ms",
            "project",
            "trunk",
            "type",
            "stamp",
            "truncated",
        ];
        // Only what is long goes: who, where and which change stay.
        for (_, value) in map.iter_mut() {
            if let Value::String(s) = value {
                *s = cut(std::mem::take(s), 256);
            }
        }
        map.retain(|k, v| HEAD.contains(&k.as_str()) || v.to_string().len() <= 512);
        // So many short fields that they are long together.
        if Value::Object(map.clone()).to_string().len() > MAX_EVENT_BYTES {
            map.retain(|k, _| HEAD.contains(&k.as_str()));
        }
    }
}

impl crate::project::Project {
    /// The diary of this project.
    pub fn events(&self) -> &EventLog {
        self.ext.events.get_or_init(|| {
            EventLog::open(self.store.dir(), self.base_name()).on_trunk(self.trunk())
        })
    }

    /// The diary of this project if it is open, without opening it.
    pub fn events_if_open(&self) -> Option<&EventLog> {
        self.ext.events.get()
    }

    /// Lets the events of an open diary go from memory, as [`EventLog::release`] does.
    pub(crate) fn release_events(&self, after: Duration) -> bool {
        self.ext.events.get().is_some_and(|log| log.release(after))
    }

    /// Records an event; never fails the operation that caused it.
    pub fn emit(&self, kind: &str, data: Value) {
        self.events().emit(kind, data);
    }

    /// `events(project, after?, limit?, wait_ms?)`: the diary from a cursor. Without `after` it
    /// answers the head so a client starts from now; `after: 0` reads from the oldest kept event.
    pub fn events_op(
        &self,
        after: Option<u64>,
        limit: Option<u64>,
        wait_ms: Option<u64>,
    ) -> Result<Value> {
        let log = self.events();
        let Some(after) = after else {
            let head = log.head();
            return Ok(json!({
                "project": self.name,
                "events": [],
                "cursor": head,
                "head": head,
                "more": false,
                "tip": self.store.tip().0,
            }));
        };
        let page = log.read(
            after,
            limit.map_or(DEFAULT_PAGE, |l| l as usize),
            wait_ms.unwrap_or(0),
        )?;
        Ok(json!({
            "project": self.name,
            "events": page.events,
            "cursor": page.cursor,
            "head": page.head,
            "oldest": page.oldest,
            "more": page.more,
            "tip": self.store.tip().0,
        }))
    }
}

/// The epoch kept in `dir` with the stamps of its birth and of its last loss. A diary without one, or
/// found with events lost, gets a new epoch.
fn epoch_of(dir: &Path, loss: bool) -> (String, u64, u64) {
    // Opening a diary and looking at one that is not open may both be the first to name it.
    static NAMING: Mutex<()> = Mutex::new(());
    let _naming = lock(&NAMING);
    let path = dir.join("epoch");
    let text = std::fs::read_to_string(&path).ok();
    let kept = text.as_deref().and_then(|text| {
        let mut fields = text.split_whitespace();
        let epoch = fields.next()?;
        let born: u64 = fields.next()?.parse().ok()?;
        let lost: u64 = fields.next()?.parse().ok()?;
        epoch
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| (epoch.to_string(), born, lost))
    });
    if let Some(kept) = kept.as_ref().filter(|_| !loss) {
        return kept.clone();
    }
    let now = stamp();
    let new = format!("{now:x}");
    let born = kept.as_ref().map_or(now, |k| k.1);
    // A file that cannot be read is a loss too.
    let lost = if loss || text.is_some() { now } else { 0 };
    let _ = std::fs::write(&path, format!("{new} {born} {lost}"));
    (new, born, lost)
}

/// Whether a reader that has seen everything up to the stamp `mark` has to open the diary kept in
/// `store_dir`, which nothing has open: it has something newer, something to say about what was
/// there, or an end to repair. When it does not, only the end of its files has been read, and it is
/// noted as followed (see [`EventLog::head_for_reader`]).
pub fn news_past(store_dir: &Path, mark: u64) -> bool {
    // Gone meanwhile: nothing is made where it was.
    if !store_dir.is_dir() {
        return false;
    }
    let dir = store_dir.join("events");
    let _ = std::fs::create_dir(&dir);
    let path = dir.join("events.log");
    let last = match last_event(&path) {
        Ok(None) => last_event(&rotated(&path)),
        found => found,
    };
    let Ok(last) = last else {
        return true;
    };
    let seq = last.as_ref().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let newest = last.as_ref().map_or(0, stamp_of);
    LAST_STAMP.fetch_max(newest, Ordering::SeqCst);
    let handed = match std::fs::read_to_string(dir.join("handed")) {
        Ok(text) => text.trim().parse().unwrap_or(u64::MAX),
        Err(_) => 0,
    };
    // It ends before what somebody was given: opening it says so.
    if handed > seq {
        return true;
    }
    let (_, born, lost) = epoch_of(&dir, false);
    let news = newest > mark || (mark > 0 && ((born > mark && seq > 0) || lost > mark));
    if !news && seq > handed {
        write_handed(&dir, seq);
    }
    news
}

/// The last event of one file of a diary, read from its end; `Err` when the end is damaged or
/// cannot be read.
fn last_event(path: &Path) -> std::result::Result<Option<Value>, ()> {
    const TAIL: u64 = 64 << 10;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let len = file.metadata().map_err(drop)?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL)))
        .map_err(drop)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(drop)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let body = bytes.strip_suffix(b"\n").ok_or(())?;
    let line = body.rsplit(|b| *b == b'\n').next().unwrap_or_default();
    let event: Value = serde_json::from_slice(line).map_err(drop)?;
    if event["seq"].is_u64() {
        Ok(Some(event))
    } else {
        Err(())
    }
}

/// How far the diary kept in `store_dir` reaches, without loading it: its epoch and the `seq` of
/// its last event that says something changed (an access or a folder photo does not); 0 when there
/// is none.
pub(crate) fn mark_of(store_dir: &Path) -> Value {
    let dir = store_dir.join("events");
    let path = dir.join("events.log");
    let epoch = std::fs::read_to_string(dir.join("epoch")).unwrap_or_default();
    let seq = last_change(&path)
        .or_else(|| last_change(&rotated(&path)))
        .unwrap_or(0);
    json!({"epoch": epoch.split_whitespace().next().unwrap_or(""), "seq": seq})
}

/// The `seq` of the last change in one file of a diary, read from its end.
fn last_change(path: &Path) -> Option<u64> {
    const CHUNK: u64 = 64 << 10;
    let mut file = File::open(path).ok()?;
    let mut end = file.metadata().ok()?.len();
    // The start of the earliest line seen, whose rest is in the chunk before.
    let mut cut = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let mut bytes = vec![0; (end - start) as usize];
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        bytes.append(&mut cut);
        let mut lines = bytes.split(|b| *b == b'\n');
        if start > 0 {
            cut = lines.next().unwrap_or_default().to_vec();
        }
        let found = lines.rev().find_map(|line| {
            let line = std::str::from_utf8(line).ok()?;
            // Cheaper than reading it: most of a diary is these.
            let noise = [r#""type":"access""#, r#""type":"folder_photo""#];
            if noise.iter().any(|kind| line.contains(kind)) {
                return None;
            }
            serde_json::from_str::<Value>(line).ok()?["seq"].as_u64()
        });
        if found.is_some() {
            return found;
        }
        end = start;
    }
    None
}

fn rotated(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.1", path.display()))
}

fn count_lines(path: &Path) -> usize {
    std::fs::read(path).map_or(0, |b| b.iter().filter(|c| **c == b'\n').count())
}

/// Overwrites the mark in place (fixed width) and waits until it is on disk. A failure only means
/// that a loss may not be noticed.
fn write_handed(dir: &Path, seq: u64) {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("handed"));
    if let Ok(mut file) = file
        && file.write_all(format!("{seq:020}").as_bytes()).is_ok()
    {
        let _ = file.sync_data();
    }
}

/// Reads `path` into `ring`, trimming a last line a crash cut short. `true` when the end of the file
/// was damaged: a line cut short, or a last line that is not an event.
fn load_into(path: &Path, ring: &mut VecDeque<Kept>) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let complete = bytes.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
    if complete < bytes.len() {
        // Only the live file is trimmed; the rotated one never grows.
        if let Ok(f) = OpenOptions::new().write(true).open(path) {
            let _ = f.set_len(complete as u64);
        }
    }
    let mut damaged = complete < bytes.len();
    let mut last_is_event = true;
    for line in bytes[..complete].split(|c| *c == b'\n') {
        if line.is_empty() {
            continue;
        }
        last_is_event = false;
        if let Ok(v) = serde_json::from_slice::<Value>(line)
            && v["seq"].is_u64()
        {
            ring.push_back(Kept::new(v));
            last_is_event = true;
        }
    }
    damaged |= !last_is_event;
    damaged
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a write that found no room leaves at the end of the diary, while it is open and after
    /// a restart, takes no other event with it.
    #[test]
    fn a_half_line_hides_no_event_written_after_it() {
        for restarted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut log = EventLog::open(dir.path(), "p");
            log.emit("one", json!({}));
            let path = dir.path().join("events/events.log");
            let good = std::fs::read(&path).unwrap();
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"{\"seq\":2,\"ty").unwrap();
            if restarted {
                log = EventLog::open(dir.path(), "p");
            }
            log.emit("two", json!({}));
            log.emit("three", json!({}));
            assert!(std::fs::read(&path).unwrap().starts_with(&good));
            let again = EventLog::open(dir.path(), "p");
            let mut ring = VecDeque::new();
            load_into(&path, &mut ring);
            let kinds: Vec<String> = ring
                .iter()
                .map(|e| serde_json::from_str::<Value>(&e.line).unwrap()["type"].to_string())
                .collect();
            assert_eq!(kinds, ["\"one\"", "\"two\"", "\"three\""], "{restarted}");
            drop(again);
        }
    }

    fn seqs(page: &Page) -> Vec<u64> {
        page.events
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn a_diary_let_go_from_memory_loses_no_event() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "p");
        for _ in 0..3 {
            log.emit("note", json!({}));
        }
        assert!(log.release(Duration::ZERO));
        log.emit("note", json!({}));
        log.emit("note", json!({}));
        assert_eq!(log.held(), 0, "an append alone does not load it");
        assert_eq!(seqs(&log.read(0, 10, 0).unwrap()), [1, 2, 3, 4, 5]);
        assert!(log.release(Duration::ZERO));
        assert_eq!(log.since(0, u64::MAX, 10).events.len(), 5);
    }

    #[test]
    fn a_diary_nobody_opened_says_whether_it_has_news_past_a_mark() {
        let dir = tempfile::tempdir().unwrap();
        let before = stamp();
        EventLog::open(dir.path(), "p").emit("note", json!({}));
        assert!(news_past(dir.path(), before));
        assert!(!news_past(dir.path(), stamp()));
    }

    #[test]
    fn events_come_in_order_without_gaps_and_a_cursor_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "p");
        for i in 0..10 {
            log.emit("land_queued", json!({"folder": format!("p-{i}")}));
        }
        let first = log.read(0, 4, 0).unwrap();
        assert_eq!(seqs(&first), vec![1, 2, 3, 4]);
        assert!(first.more);
        let rest = log.read(first.cursor, 100, 0).unwrap();
        assert_eq!(seqs(&rest), (5..=10).collect::<Vec<_>>());
        assert!(!rest.more);
        assert_eq!(rest.events[0]["type"], "land_queued");
        assert_eq!(rest.events[0]["project"], "p");
        let none = log.read(rest.cursor, 100, 0).unwrap();
        assert!(none.events.is_empty());
        assert_eq!(none.cursor, 10);
    }

    #[test]
    fn the_cursor_survives_a_restart_and_a_cut_line_is_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        {
            let log = EventLog::open(dir.path(), "p");
            for _ in 0..5 {
                log.emit("x", json!({}));
            }
        }
        // A crash in the middle of a write leaves half a line.
        let path = dir.path().join("events").join("events.log");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"seq\":6,\"ty").unwrap();
        drop(f);
        let log = EventLog::open(dir.path(), "p");
        assert_eq!(log.head(), 5);
        assert_eq!(log.emit("y", json!({})), 6);
        let page = log.read(3, 100, 0).unwrap();
        assert_eq!(seqs(&page), vec![4, 5, 6]);
        let again = EventLog::open(dir.path(), "p");
        assert_eq!(
            seqs(&again.read(0, 100, 0).unwrap()),
            vec![1, 2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn a_cursor_out_of_retention_or_from_the_future_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open_with(dir.path(), "p", 3);
        for _ in 0..20 {
            log.emit("x", json!({}));
        }
        let old = log.read(2, 10, 0).unwrap_err();
        assert_eq!(old.code, ErrorCode::Gone);
        assert_eq!(old.details["resync_from"]["seq"], 20);
        let future = log.read(99, 10, 0).unwrap_err();
        assert_eq!(future.code, ErrorCode::Gone);
        // What is kept still reads; after a reopen the same window is there.
        let oldest = log.read(0, 100, 0);
        assert!(oldest.is_err(), "event 1 was dropped");
        let reopened = EventLog::open_with(dir.path(), "p", 3);
        assert_eq!(reopened.head(), 20);
    }

    #[test]
    fn a_waiting_read_wakes_when_an_event_arrives_and_returns_empty_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let log = std::sync::Arc::new(EventLog::open(dir.path(), "p"));
        let started = Instant::now();
        let empty = log.read(0, 10, 150).unwrap();
        assert!(empty.events.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(140));
        let writer = std::sync::Arc::clone(&log);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            writer.emit("land_entered", json!({"tx": 7}));
        });
        let started = Instant::now();
        let page = log.read(0, 10, 5000).unwrap();
        handle.join().unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0]["tx"], 7);
        assert!(started.elapsed() < Duration::from_millis(1000));
    }

    #[test]
    fn the_epoch_stays_with_the_diary_and_changes_when_what_was_read_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let first = {
            let log = EventLog::open(dir.path(), "p");
            log.emit("x", json!({}));
            log.epoch().to_string()
        };
        assert_eq!(EventLog::open(dir.path(), "p").epoch(), first);
        EventLog::open(dir.path(), "p").read(0, 10, 0).unwrap();
        std::fs::remove_file(dir.path().join("events").join("events.log")).unwrap();
        assert_ne!(EventLog::open(dir.path(), "p").epoch(), first);
    }

    /// What a power cut leaves: the diary as it was after `keep` events, and `tail` after them.
    fn cut(dir: &Path, keep: usize, tail: &[u8]) {
        let path = dir.join("events").join("events.log");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut bytes: Vec<u8> = text
            .split_inclusive('\n')
            .take(keep)
            .collect::<String>()
            .into_bytes();
        bytes.extend_from_slice(tail);
        std::fs::write(&path, bytes).unwrap();
    }

    fn five_events(dir: &Path) -> String {
        let log = EventLog::open(dir, "p");
        for _ in 0..5 {
            log.emit("x", json!({}));
        }
        log.epoch().to_string()
    }

    #[test]
    fn a_damaged_end_starts_a_new_epoch_once() {
        for tail in [&b"{\"seq\":4,\"ty"[..], &[0u8; 64][..], &b"\0\0\0\n"[..]] {
            let dir = tempfile::tempdir().unwrap();
            let before = five_events(dir.path());
            cut(dir.path(), 3, tail);
            let log = EventLog::open(dir.path(), "p");
            assert_ne!(log.epoch(), before, "{tail:?}");
            assert_eq!(log.head(), 3);
            let after = log.epoch().to_string();
            log.emit("y", json!({}));
            drop(log);
            assert_eq!(EventLog::open(dir.path(), "p").epoch(), after, "{tail:?}");
        }
    }

    #[test]
    fn losing_whole_lines_a_reader_was_given_starts_a_new_epoch_once() {
        let dir = tempfile::tempdir().unwrap();
        let before = five_events(dir.path());
        assert_eq!(
            EventLog::open(dir.path(), "p")
                .read(0, 100, 0)
                .unwrap()
                .cursor,
            5
        );
        // A clean restart changes nothing.
        assert_eq!(EventLog::open(dir.path(), "p").epoch(), before);
        cut(dir.path(), 3, b"");
        let log = EventLog::open(dir.path(), "p");
        assert_ne!(log.epoch(), before);
        let after = log.epoch().to_string();
        drop(log);
        assert_eq!(EventLog::open(dir.path(), "p").epoch(), after);
    }

    #[test]
    fn losing_lines_nobody_was_given_keeps_the_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let before = five_events(dir.path());
        assert_eq!(
            EventLog::open(dir.path(), "p")
                .read(0, 3, 0)
                .unwrap()
                .cursor,
            3
        );
        cut(dir.path(), 4, b"");
        assert_eq!(EventLog::open(dir.path(), "p").epoch(), before);
    }

    #[test]
    fn photos_are_coalesced_per_folder_and_second() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "p");
        for _ in 0..50 {
            log.emit_photo("p-01", json!({"folder": "p-01"}));
            log.emit_photo("p-02", json!({"folder": "p-02"}));
        }
        let page = log.read(0, 1000, 0).unwrap();
        assert_eq!(page.events.len(), 2);
    }

    #[test]
    fn an_event_and_the_whole_diary_are_bounded_in_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "p");
        log.emit(
            "x",
            json!({"task": "a".repeat(4 << 20), "paths": vec!["b"; 100_000]}),
        );
        let event = &log.read(0, 10, 0).unwrap().events[0];
        assert!(event.to_string().len() <= 20_000);
        assert_eq!(event["type"], "x");
        for _ in 0..5_000 {
            log.emit("x", json!({"task": "a".repeat(8 << 10)}));
        }
        let kept: u64 = ["events.log", "events.log.1"]
            .iter()
            .filter_map(|n| std::fs::metadata(dir.path().join("events").join(n)).ok())
            .map(|m| m.len())
            .sum();
        assert!(kept <= 34 << 20, "{kept} bytes on disk");
        let head = log.head();
        let page = log.read(head - 1000, 1000, 0).unwrap();
        let bytes: usize = page.events.iter().map(|e| e.to_string().len()).sum();
        assert!(bytes <= 5 << 20 && page.more, "{bytes} bytes in one page");
    }

    #[test]
    fn an_oversized_event_keeps_who_where_and_which_change() {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path(), "p");
        let long: Vec<String> = vec!["p".repeat(2000); 100];
        log.emit(
            "x",
            json!({"folder": "demo-01", "tx": 7, "agent": "a", "paths": long, "more": long}),
        );
        let event = &log.read(0, 10, 0).unwrap().events[0];
        assert!(event.to_string().len() <= MAX_EVENT_BYTES, "{event}");
        assert_eq!(event["folder"], "demo-01");
        assert_eq!(event["tx"], 7);
        assert_eq!(event["agent"], "a");
        assert_eq!(event["truncated"], true);
        assert!(event.get("paths").is_none(), "{event}");
    }
}

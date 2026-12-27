//! The index on disk: an append-only journal of rows and an append-only file of vectors.
//!
//! Layout of a directory: `meta.json` (format, embedder, dimension, encoding, generation),
//! `vectors.<generation>.bin` (fixed-size records, one per slot) and `rows.<generation>.jsonl` (one line
//! per update: what changed, how many slots there are now and the BLAKE3 of the vectors it added). An
//! update appends only what is new; when too many slots are dead or the journal is long, a new
//! generation is written whole and `meta.json` is renamed over the old one. A torn last line is ignored
//! and cut off by the next update. An index in use holds its vectors if they are not too big, and reads
//! them a piece at a time otherwise. Vectors that do not match their checksum, or a journal that does not parse, are `Damaged`:
//! the caller rebuilds from scratch. Everything in here can be rebuilt from the trunk.

// lang:file

use jig_fs::os::FileExt;
use jig_types::tr;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::fs::File;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::chunk::{MAX_FILE_BYTES, chunk_text, is_indexable_path};
use crate::embed::{Embedder, Role};
use crate::{Result, SearchError};

const FORMAT_VERSION: u32 = 2;
const META_FILE: &str = "meta.json";
/// Texts embedded per call to the embedder.
const BATCH: usize = 32;
/// Updates in one generation before it is written whole again.
const MAX_RECORDS: usize = 128;
/// Dead slots that are always tolerated; above this, more than a quarter of the live ones forces a
/// rewrite.
const DEAD_MIN: usize = 256;
/// Bytes of vectors read at a time.
const PIECE: usize = 1 << 18;
/// Vectors up to this many bytes stay with an index once a search has read them.
const HELD_MAX: usize = 96 << 20;

/// What an item of the index is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    /// A chunk of a file of the trunk.
    Code,
    /// The card of a change (`@N`).
    Change,
}

/// One row of the matrix, described.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Code chunk or change card.
    pub k: ItemKind,
    /// Path of the file (code only).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub p: String,
    /// First line (code only).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub s: u32,
    /// Last line (code only).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub e: u32,
    /// The change (cards only).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub t: u64,
    /// BLAKE3 of the embedded text: equal text, equal vector.
    pub x: String,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}
fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// How a vector is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Encoding {
    /// Four bytes per component.
    F32,
}

impl Encoding {
    fn record(self, dim: usize) -> usize {
        match self {
            Encoding::F32 => dim * 4,
        }
    }

    fn encode(self, v: &[f32], out: &mut Vec<u8>) {
        match self {
            Encoding::F32 => out.extend(v.iter().flat_map(|x| x.to_le_bytes())),
        }
    }

    fn decode(self, record: &[u8]) -> Vec<f32> {
        match self {
            Encoding::F32 => {
                let (words, _) = record.as_chunks::<4>();
                words.iter().map(|b| f32::from_le_bytes(*b)).collect()
            }
        }
    }

    /// The dot product of `query` with a stored vector.
    fn score(self, query: &[f32], record: &[u8]) -> f32 {
        match self {
            Encoding::F32 => dot(query, record),
        }
    }
}

/// How new indexes store their vectors.
const ENCODING: Encoding = Encoding::F32;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Head {
    version: u32,
    embedder: String,
    dim: usize,
    encoding: Encoding,
    generation: u64,
}

impl Head {
    fn vectors(&self) -> String {
        format!("vectors.{}.bin", self.generation)
    }
    fn journal(&self) -> String {
        format!("rows.{}.jsonl", self.generation)
    }
}

/// The chunks of one file: the hash of its content and, per chunk, first line, last line, key and slot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileRows {
    h: String,
    c: Vec<(u32, u32, String, u32)>,
}

/// One line of the journal.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Delta {
    /// Tip of the trunk the code was read at.
    tip: u64,
    /// Files cut again; `None` for one that left the trunk.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    files: BTreeMap<String, Option<FileRows>>,
    /// Cards added or embedded again: key and slot.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    cards: BTreeMap<u64, (String, u32)>,
    /// Slots in the vectors file after this update.
    slots: u32,
    /// BLAKE3 of the vectors this update added.
    sum: String,
}

/// What the journal adds up to.
#[derive(Debug, Default)]
struct State {
    tip: u64,
    files: BTreeMap<String, FileRows>,
    cards: BTreeMap<u64, (String, u32)>,
    slots: u32,
}

impl State {
    fn apply(&mut self, d: Delta) {
        self.tip = d.tip;
        self.slots = d.slots;
        for (path, rows) in d.files {
            match rows {
                Some(rows) => self.files.insert(path, rows),
                None => self.files.remove(&path),
            };
        }
        self.cards.extend(d.cards);
    }

    /// Rows in their order (code by path and line, then cards by change), and their slots.
    fn rows(self) -> (BTreeMap<String, String>, Vec<Item>, Vec<u32>) {
        let (mut files, mut items, mut slots) = (BTreeMap::new(), Vec::new(), Vec::new());
        for (path, rows) in self.files {
            for (s, e, x, slot) in rows.c {
                items.push(Item {
                    k: ItemKind::Code,
                    p: path.clone(),
                    s,
                    e,
                    t: 0,
                    x,
                });
                slots.push(slot);
            }
            files.insert(path, rows.h);
        }
        for (t, (x, slot)) in self.cards {
            items.push(card_item(t, x));
            slots.push(slot);
        }
        (files, items, slots)
    }
}

fn card_item(t: u64, x: String) -> Item {
    Item {
        k: ItemKind::Change,
        p: String::new(),
        s: 0,
        e: 0,
        t,
        x,
    }
}

/// A file of the trunk to index.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Path inside the project.
    pub path: String,
    /// BLAKE3 of its content, in hex (what the store already has).
    pub hash: String,
}

/// The text of a change card; the caller composes it (motive, task, notes, paths).
#[derive(Debug, Clone)]
pub struct Card {
    /// The change.
    pub tx: u64,
    /// What is embedded.
    pub text: String,
}

/// Progress callback: texts embedded so far, texts to embed in total.
pub type Progress<'a> = &'a dyn Fn(usize, usize);

/// What one update did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpdateStats {
    /// Texts sent to the embedder.
    pub embedded: usize,
    /// Rows whose vector was reused (same text already indexed).
    pub reused: usize,
    /// Files read and cut again.
    pub files_changed: usize,
    /// Files whose chunks were kept untouched.
    pub files_kept: usize,
    /// Files that are no longer in the trunk.
    pub files_removed: usize,
    /// Cards embedded.
    pub cards_new: usize,
    /// Rows in the index afterwards.
    pub rows: usize,
    /// Wall time.
    pub ms: u64,
}

/// An index opened for use: the rows in memory, the vectors on disk.
#[derive(Debug)]
pub struct Index {
    head: Head,
    tip: u64,
    /// Every indexable file seen, with the BLAKE3 of its content.
    files: BTreeMap<String, String>,
    items: Vec<Item>,
    /// Slot of the vector of each item.
    slots: Vec<u32>,
    /// Slots written in the vectors file, live or not.
    total: u32,
    /// Lines of the journal, and their bytes.
    records: usize,
    journal_len: u64,
    vectors: Arc<File>,
    /// All the vectors, after the first search of an index they fit.
    held: OnceLock<Vec<u8>>,
    /// Bytes of vectors read from disk so far.
    read: AtomicU64,
}

/// What `load` found.
#[derive(Debug)]
pub enum Loaded {
    /// Nothing there, or built by another embedder or format.
    Missing,
    /// There but unusable; the reason is for the log. Rebuild.
    Damaged(String),
    /// Ready to use.
    Ready(Index),
}

/// One question to [`Index::search_many`].
#[derive(Debug, Clone, Copy)]
pub struct Ask {
    /// Only rows of this kind; `None` for all.
    pub kind: Option<ItemKind>,
    /// How many rows at most.
    pub n: usize,
    /// How many chunks of one file at most.
    pub per_file: usize,
}

impl Ask {
    fn takes(&self, kind: ItemKind) -> bool {
        self.kind.is_none_or(|k| k == kind)
    }
}

/// One search result row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// Row of the index.
    pub row: usize,
    /// Cosine similarity (vectors are normalized).
    pub score: f32,
}

impl Index {
    /// What it takes in memory once searched, roughly.
    pub fn weight(&self) -> u64 {
        let items: usize = (self.items.iter())
            .map(|i| std::mem::size_of::<Item>() + 4 + i.p.len() + i.x.len())
            .sum();
        let files: usize = (self.files.iter())
            .map(|(path, hash)| path.len() + hash.len() + 64)
            .sum();
        (items + files + self.held_len().unwrap_or(0)) as u64
    }
    /// Bytes of vectors this index holds once searched; `None` if too big to hold.
    fn held_len(&self) -> Option<usize> {
        let len = self.total as usize * self.head.encoding.record(self.head.dim);
        (len <= HELD_MAX).then_some(len)
    }
    /// Rows.
    pub fn rows(&self) -> usize {
        self.items.len()
    }
    /// The items, in row order.
    pub fn items(&self) -> &[Item] {
        &self.items
    }
    /// Tip of the trunk the code was indexed at.
    pub fn tip(&self) -> u64 {
        self.tip
    }
    /// Embedder id the vectors belong to.
    pub fn embedder_id(&self) -> &str {
        &self.head.embedder
    }
    /// Vector length.
    pub fn dim(&self) -> usize {
        self.head.dim
    }
    /// Files indexed.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
    /// How many rows are of `kind`.
    pub fn count(&self, kind: ItemKind) -> usize {
        self.items.iter().filter(|i| i.k == kind).count()
    }

    /// Bytes of vectors this index has read from disk, for its searches and its rows.
    pub fn vector_bytes_read(&self) -> u64 {
        self.read.load(AtomicOrdering::Relaxed)
    }

    fn read_vectors(&self, into: &mut [u8], from: u64) -> Result<()> {
        self.vectors.read_exact_at(into, from)?;
        self.read
            .fetch_add(into.len() as u64, AtomicOrdering::Relaxed);
        Ok(())
    }

    fn record_of(&self, slot: u32) -> Result<Vec<u8>> {
        let size = self.head.encoding.record(self.head.dim);
        let mut record = vec![0u8; size];
        self.read_vectors(&mut record, u64::from(slot) * size as u64)?;
        Ok(record)
    }

    /// The vector of a row, read from disk.
    pub fn vector(&self, row: usize) -> Result<Vec<f32>> {
        Ok(self.head.encoding.decode(&self.record_of(self.slots[row])?))
    }

    /// All the vectors, read by the first search that wants them; `None` if too big to hold.
    fn held(&self) -> Result<Option<&[u8]>> {
        let Some(len) = self.held_len() else {
            return Ok(None);
        };
        if let Some(all) = self.held.get() {
            return Ok(Some(all));
        }
        let mut all = vec![0u8; len];
        self.read_vectors(&mut all, 0)?;
        Ok(Some(self.held.get_or_init(|| all)))
    }

    /// The score of every slot in `wanted`, reading the vectors a piece at a time and leaving on disk
    /// the pieces that hold none of them. The other slots are not to be looked at.
    fn streamed_scores(&self, query: &[f32], wanted: &[bool]) -> Result<Vec<f32>> {
        let size = self.head.encoding.record(self.head.dim);
        let total = self.total as usize;
        let per = (PIECE / size).max(1);
        let mut piece = vec![0u8; per.min(total) * size];
        let mut scores = vec![0f32; total];
        for (i, wanted) in wanted.chunks(per).enumerate() {
            if !wanted.contains(&true) {
                continue;
            }
            let part = &mut piece[..wanted.len() * size];
            self.read_vectors(part, (i * per * size) as u64)?;
            for (k, record) in part.chunks_exact(size).enumerate() {
                scores[i * per + k] = self.head.encoding.score(query, record);
            }
        }
        Ok(scores)
    }

    /// The `n` rows most similar to `query` (best first), at most `per_file` chunks of one file.
    /// Brute force: one dot product per stored vector.
    pub fn search(
        &self,
        query: &[f32],
        kind: Option<ItemKind>,
        n: usize,
        per_file: usize,
    ) -> Result<Vec<Hit>> {
        let ask = Ask { kind, n, per_file };
        Ok(self.search_many(query, &[ask])?.pop().unwrap_or_default())
    }

    /// One answer per ask, in order, as [`Index::search`] would give it. Vectors that are not held
    /// are read once for all of them.
    pub fn search_many(&self, query: &[f32], asks: &[Ask]) -> Result<Vec<Vec<Hit>>> {
        if query.len() != self.head.dim {
            return Ok(vec![Vec::new(); asks.len()]);
        }
        let held = self.held()?;
        let streamed = match held {
            Some(_) => Vec::new(),
            None => {
                let mut wanted = vec![false; self.total as usize];
                for (item, &slot) in self.items.iter().zip(&self.slots) {
                    if asks.iter().any(|a| a.n > 0 && a.takes(item.k)) {
                        wanted[slot as usize] = true;
                    }
                }
                self.streamed_scores(query, &wanted)?
            }
        };
        let size = self.head.encoding.record(self.head.dim);
        let score = |slot: usize| match held {
            // Held vectors are scored only for the rows asked about.
            Some(all) => self.head.encoding.score(query, &all[slot * size..][..size]),
            None => streamed[slot],
        };
        Ok(asks.iter().map(|ask| self.best(ask, &score)).collect())
    }

    /// The answer to one ask, given the score of a slot.
    fn best(&self, ask: &Ask, score: &impl Fn(usize) -> f32) -> Vec<Hit> {
        let Ask { n, per_file, .. } = *ask;
        if n == 0 {
            return Vec::new();
        }
        let keep = (n * per_file.max(1) * 3).max(64);
        let mut heap: BinaryHeap<Reverse<Scored>> = BinaryHeap::with_capacity(keep + 1);
        for (row, item) in self.items.iter().enumerate() {
            if !ask.takes(item.k) {
                continue;
            }
            let score = score(self.slots[row] as usize);
            if heap.len() < keep {
                heap.push(Reverse(Scored(score, row)));
            } else if heap
                .peek()
                .is_some_and(|Reverse(min)| Scored(score, row) > *min)
            {
                heap.pop();
                heap.push(Reverse(Scored(score, row)));
            }
        }
        let mut ranked: Vec<Scored> = heap.into_iter().map(|Reverse(s)| s).collect();
        ranked.sort_by(|a, b| b.cmp(a));
        let mut per: HashMap<&str, usize> = HashMap::new();
        let mut hits = Vec::new();
        for Scored(score, row) in ranked {
            let item = &self.items[row];
            if item.k == ItemKind::Code {
                let seen = per.entry(item.p.as_str()).or_insert(0);
                if *seen >= per_file.max(1) {
                    continue;
                }
                *seen += 1;
            }
            hits.push(Hit { row, score });
            if hits.len() == n {
                break;
            }
        }
        hits
    }
}

/// Score and row, ordered by score and then by the lower row first (so ties are deterministic).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Scored(f32, usize);

impl Eq for Scored {}
impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0).then(other.1.cmp(&self.1))
    }
}

fn dot(a: &[f32], stored: &[u8]) -> f32 {
    let (words, _) = stored.as_chunks::<4>();
    let mut acc = [0f32; 8];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<8>(), words.as_chunks::<8>());
    let tail: f32 = (ra.iter().zip(rb))
        .map(|(x, y)| x * f32::from_le_bytes(*y))
        .sum();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..8 {
            acc[k] += x[k] * f32::from_le_bytes(y[k]);
        }
    }
    acc.iter().sum::<f32>() + tail
}

fn hash_hex(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// BLAKE3 of `len` bytes of `file` from `from`, read a piece at a time.
fn sum_of(file: &File, from: u64, len: u64) -> std::io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut piece = vec![0u8; PIECE.min(len as usize)];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(PIECE as u64) as usize;
        file.read_exact_at(&mut piece[..n], from + done)?;
        hasher.update(&piece[..n]);
        done += n as u64;
    }
    Ok(hasher.finalize())
}

fn damaged(why: impl std::fmt::Display) -> Loaded {
    Loaded::Damaged(why.to_string())
}

/// Reads the index in `dir` if it was built by embedder `embedder_id` with `dim` dimensions.
pub fn load(dir: &Path, embedder_id: &str, dim: usize) -> Loaded {
    match load_once(dir, embedder_id, dim) {
        // A rewrite may have replaced the generation between the two reads.
        Loaded::Damaged(_) => load_once(dir, embedder_id, dim),
        other => other,
    }
}

#[derive(Deserialize)]
struct Version {
    version: u32,
}

fn load_once(dir: &Path, embedder_id: &str, dim: usize) -> Loaded {
    let bytes = match std::fs::read(dir.join(META_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return damaged(format!("meta.json: {e}")),
    };
    match serde_json::from_slice::<Version>(&bytes) {
        Ok(v) if v.version != FORMAT_VERSION => return Loaded::Missing,
        Ok(_) => {}
        Err(e) => {
            return damaged(
                tr!(es: "meta.json no se entiende: {e}", en: "meta.json cannot be understood: {e}"),
            );
        }
    }
    let head: Head = match serde_json::from_slice(&bytes) {
        Ok(h) => h,
        Err(e) => {
            return damaged(
                tr!(es: "meta.json no se entiende: {e}", en: "meta.json cannot be understood: {e}"),
            );
        }
    };
    if head.embedder != embedder_id || head.dim != dim || head.encoding != ENCODING {
        return Loaded::Missing;
    }
    let size = head.encoding.record(dim) as u64;
    let journal = match std::fs::read(dir.join(head.journal())) {
        Ok(b) => b,
        Err(e) => return damaged(format!("{}: {e}", head.journal())),
    };
    let vectors = match File::open(dir.join(head.vectors())) {
        Ok(f) => f,
        Err(e) => return damaged(format!("{}: {e}", head.vectors())),
    };
    let mut state = State::default();
    let (mut records, mut journal_len) = (0, 0);
    // Only whole lines count: what a crash left half written is cut off by the next update.
    for line in journal.split_inclusive(|b| *b == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        let delta: Delta = match serde_json::from_slice(line) {
            Ok(d) => d,
            Err(e) => {
                return damaged(
                    tr!(es: "{} no se entiende: {e}", en: "{} cannot be understood: {e}", head.journal()),
                );
            }
        };
        let from = u64::from(state.slots) * size;
        let Some(len) = (u64::from(delta.slots) * size).checked_sub(from) else {
            return damaged(format!("{} retrocede", head.journal()));
        };
        match sum_of(&vectors, from, len) {
            Ok(sum) if sum.to_hex().as_str() == delta.sum => {}
            Ok(_) => {
                return damaged(
                    tr!(es: "{} no coincide con su suma de control", en: "{} does not match its checksum",
                        head.vectors()
                    ),
                );
            }
            Err(e) => return damaged(format!("{}: {e}", head.vectors())),
        }
        state.apply(delta);
        records += 1;
        journal_len += line.len() as u64;
    }
    if records == 0 {
        return damaged(tr!(es: "{} está vacío", en: "{} is empty", head.journal()));
    }
    let (tip, total) = (state.tip, state.slots);
    let (files, items, slots) = state.rows();
    if slots.iter().any(|&s| s >= total) {
        return damaged(
            tr!(es: "{} apunta fuera de los vectores", en: "{} points outside the vectors", head.journal()),
        );
    }
    Loaded::Ready(Index {
        head,
        tip,
        files,
        items,
        slots,
        total,
        records,
        journal_len,
        vectors: Arc::new(vectors),
        held: OnceLock::new(),
        read: AtomicU64::new(0),
    })
}

/// Whether `dir` holds an index of an older format, which nothing reads again.
pub fn is_outdated(dir: &Path) -> bool {
    std::fs::read(dir.join(META_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Version>(&b).ok())
        .is_some_and(|v| v.version < FORMAT_VERSION)
}

/// Whether `index` still is what `dir` holds.
fn is_current(index: &Index, dir: &Path) -> bool {
    let head = std::fs::read(dir.join(META_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<Head>(&b).ok());
    head.is_some_and(|h| h.generation == index.head.generation)
        && std::fs::metadata(dir.join(index.head.journal()))
            .is_ok_and(|m| m.len() == index.journal_len)
}

/// Writes new vectors at the end of a vectors file, embedding them a batch at a time.
struct Appender<'a> {
    embedder: &'a dyn Embedder,
    encoding: Encoding,
    path: PathBuf,
    /// Slots already there when this update began.
    base: u32,
    next: u32,
    file: Option<File>,
    texts: Vec<String>,
    hasher: blake3::Hasher,
    bytes: Vec<u8>,
}

impl Appender<'_> {
    /// The slot the vector of `text` will have.
    fn push(&mut self, text: String) -> Result<u32> {
        self.texts.push(text);
        let slot = self.next;
        self.next += 1;
        if self.texts.len() == BATCH {
            self.flush()?;
        }
        Ok(slot)
    }

    fn open(&mut self) -> Result<&mut File> {
        if self.file.is_none() {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&self.path)?;
            let end = u64::from(self.base) * self.encoding.record(self.embedder.dim()) as u64;
            // Cuts off what an update that did not finish left.
            file.set_len(end)?;
            file.seek(std::io::SeekFrom::Start(end))?;
            self.file = Some(file);
        }
        self.file.as_mut().ok_or_else(|| {
            SearchError(tr!(es: "no pude abrir los vectores", en: "could not open the vectors"))
        })
    }

    fn flush(&mut self) -> Result<()> {
        if self.texts.is_empty() {
            return Ok(());
        }
        let dim = self.embedder.dim();
        let got = self.embedder.embed(&self.texts, Role::Passage)?;
        if got.len() != self.texts.len() || got.iter().any(|v| v.len() != dim) {
            return Err(SearchError(
                tr!(es: "el calculador de vectores {} devolvió vectores que no son de {dim} dimensiones", en: "the vector calculator {} returned vectors that are not of {dim} dimensions",
                    self.embedder.id()
                ),
            ));
        }
        self.texts.clear();
        self.bytes.clear();
        for v in &got {
            self.encoding.encode(v, &mut self.bytes);
        }
        self.hasher.update(&self.bytes);
        let bytes = std::mem::take(&mut self.bytes);
        self.open()?.write_all(&bytes)?;
        self.bytes = bytes;
        Ok(())
    }
}

/// Brings the index in `dir` up to date, writing only what is new.
///
/// `prev` is the index as loaded (ignored when it belongs to another embedder). `files` is every file of
/// the trunk (only indexable ones are used); a file whose hash equals the indexed one is not read.
/// `cards` are the change cards to add or refresh; cards already indexed with the same text, and cards not
/// listed, stay as they are. A chunk or card whose text is already indexed keeps its vector, so only new
/// texts reach the embedder. `progress` counts files and cards gone through.
#[allow(clippy::too_many_arguments)]
pub fn update(
    dir: &Path,
    prev: Option<&Index>,
    embedder: &dyn Embedder,
    files: &[SourceFile],
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
    cards: &[Card],
    tip: u64,
    progress: Progress<'_>,
) -> Result<(Index, UpdateStats)> {
    let started = Instant::now();
    let (id, dim) = (embedder.id(), embedder.dim());
    let mine = prev.filter(|p| p.head.embedder == id && p.head.dim == dim);
    // Somebody else may have written since `prev` was read: then what is on disk counts.
    let reloaded = match mine {
        Some(p) if !is_current(p, dir) => match load(dir, &id, dim) {
            Loaded::Ready(index) => Some(index),
            _ => None,
        },
        _ => None,
    };
    let prev = match mine {
        Some(p) if is_current(p, dir) => Some(p),
        _ => reloaded.as_ref(),
    };
    let mut stats = UpdateStats::default();

    let mut old_by_path: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut old_by_key: HashMap<&str, u32> = HashMap::new();
    let mut old_card: HashMap<u64, usize> = HashMap::new();
    if let Some(p) = prev {
        for (row, item) in p.items.iter().enumerate() {
            old_by_key.entry(item.x.as_str()).or_insert(p.slots[row]);
            match item.k {
                ItemKind::Code => old_by_path.entry(item.p.as_str()).or_default().push(row),
                ItemKind::Change => {
                    old_card.insert(item.t, row);
                }
            }
        }
    }

    let mut sorted: Vec<&SourceFile> = files
        .iter()
        .filter(|f| is_indexable_path(&f.path))
        .collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));

    let head = match prev {
        Some(p) => p.head.clone(),
        None => Head {
            version: FORMAT_VERSION,
            embedder: id.clone(),
            dim,
            encoding: ENCODING,
            generation: generation_in(dir) + 1,
        },
    };
    std::fs::create_dir_all(dir)?;
    let base = prev.map_or(0, |p| p.total);
    let mut out = Appender {
        embedder,
        encoding: head.encoding,
        path: dir.join(head.vectors()),
        base,
        next: base,
        file: None,
        texts: Vec::new(),
        hasher: blake3::Hasher::new(),
        bytes: Vec::new(),
    };
    let mut fresh: HashMap<String, u32> = HashMap::new();
    let mut slot_of = |key: &str, text: Option<&str>, out: &mut Appender<'_>| -> Result<u32> {
        if let Some(&slot) = old_by_key.get(key).or_else(|| fresh.get(key)) {
            return Ok(slot);
        }
        let slot = out.push(text.unwrap_or_default().to_string())?;
        fresh.insert(key.to_string(), slot);
        Ok(slot)
    };

    let mut delta = Delta {
        tip,
        ..Delta::default()
    };
    let mut new_files: BTreeMap<String, String> = BTreeMap::new();
    let mut items: Vec<Item> = Vec::new();
    let mut slots: Vec<u32> = Vec::new();
    let total_steps = sorted.len() + cards.len();
    progress(0, total_steps);
    for (step, f) in sorted.iter().enumerate() {
        new_files.insert(f.path.clone(), f.hash.clone());
        if let Some(p) = prev
            && p.files.get(&f.path) == Some(&f.hash)
        {
            stats.files_kept += 1;
            for &row in old_by_path.get(f.path.as_str()).into_iter().flatten() {
                items.push(p.items[row].clone());
                slots.push(p.slots[row]);
            }
            continue;
        }
        stats.files_changed += 1;
        let mut rows = FileRows {
            h: f.hash.clone(),
            c: Vec::new(),
        };
        let text = read(&f.path)
            .filter(|b| b.len() <= MAX_FILE_BYTES && !b.contains(&0))
            .and_then(|b| String::from_utf8(b).ok());
        for chunk in text.iter().flat_map(|t| chunk_text(t)) {
            let embedded = format!("{}\n{}", f.path, chunk.text);
            let x = hash_hex(&embedded);
            let slot = slot_of(&x, Some(&embedded), &mut out)?;
            rows.c.push((chunk.start, chunk.end, x.clone(), slot));
            items.push(Item {
                k: ItemKind::Code,
                p: f.path.clone(),
                s: chunk.start,
                e: chunk.end,
                t: 0,
                x,
            });
            slots.push(slot);
        }
        delta.files.insert(f.path.clone(), Some(rows));
        progress(step + 1, total_steps);
    }
    if let Some(p) = prev {
        for gone in p.files.keys().filter(|k| !new_files.contains_key(*k)) {
            delta.files.insert(gone.clone(), None);
            stats.files_removed += 1;
        }
    }

    let by_tx: BTreeMap<u64, &Card> = cards.iter().map(|c| (c.tx, c)).collect();
    let mut card_rows: Vec<u64> = old_card.keys().copied().collect();
    card_rows.extend(by_tx.keys().copied());
    card_rows.sort_unstable();
    card_rows.dedup();
    for tx in card_rows {
        let old = prev.and_then(|p| old_card.get(&tx).map(|&r| (&p.items[r].x, p.slots[r])));
        let (x, slot) = match by_tx.get(&tx) {
            Some(c) => {
                let x = hash_hex(&c.text);
                match old {
                    Some((key, slot)) if *key == x => (x, slot),
                    _ => {
                        if !old_by_key.contains_key(x.as_str()) {
                            stats.cards_new += 1;
                        }
                        let slot = slot_of(&x, Some(&c.text), &mut out)?;
                        delta.cards.insert(tx, (x.clone(), slot));
                        (x, slot)
                    }
                }
            }
            None => match old {
                Some((x, slot)) => (x.clone(), slot),
                None => continue,
            },
        };
        items.push(card_item(tx, x));
        slots.push(slot);
    }
    out.flush()?;
    progress(total_steps, total_steps);

    stats.embedded = (out.next - base) as usize;
    stats.reused = slots.iter().filter(|&&s| s < base).count();
    stats.rows = items.len();

    // Nothing moved: nothing is written.
    if let Some(p) = prev
        && p.tip == tip
        && delta.files.is_empty()
        && delta.cards.is_empty()
    {
        stats.ms = started.elapsed().as_millis() as u64;
        let same = Index {
            head,
            tip,
            files: new_files,
            items,
            slots,
            total: p.total,
            records: p.records,
            journal_len: p.journal_len,
            vectors: Arc::clone(&p.vectors),
            held: OnceLock::new(),
            read: AtomicU64::new(0),
        };
        return Ok((same, stats));
    }

    delta.slots = out.next;
    delta.sum = out.hasher.finalize().to_hex().to_string();
    out.open()?.sync_all()?;
    let line = journal_line(&delta)?;
    let journal = dir.join(head.journal());
    let (records, journal_len) = match prev {
        Some(p) => {
            let mut f = std::fs::OpenOptions::new().write(true).open(&journal)?;
            f.set_len(p.journal_len)?;
            f.seek(std::io::SeekFrom::Start(p.journal_len))?;
            f.write_all(&line)?;
            f.sync_all()?;
            (p.records + 1, p.journal_len + line.len() as u64)
        }
        None => {
            write_atomic(&journal, &line)?;
            write_head(dir, &head)?;
            remove_other_generations(dir, &head);
            (1, line.len() as u64)
        }
    };
    let mut index = Index {
        total: out.next,
        vectors: Arc::new(File::open(dir.join(head.vectors()))?),
        head,
        tip,
        files: new_files,
        items,
        slots,
        records,
        journal_len,
        held: OnceLock::new(),
        read: AtomicU64::new(0),
    };
    let live = {
        let mut used = index.slots.clone();
        used.sort_unstable();
        used.dedup();
        used.len()
    };
    let dead = index.total as usize - live;
    if dead > (live / 4).max(DEAD_MIN) || index.records > MAX_RECORDS {
        compact(dir, &mut index)?;
    }
    stats.ms = started.elapsed().as_millis() as u64;
    Ok((index, stats))
}

/// Writes a new generation with only the live vectors and a journal of one line.
fn compact(dir: &Path, index: &mut Index) -> Result<()> {
    let head = Head {
        generation: index.head.generation + 1,
        ..index.head.clone()
    };
    let tmp = dir.join(format!(".{}.tmp", head.vectors()));
    let mut hasher = blake3::Hasher::new();
    let mut moved: HashMap<u32, u32> = HashMap::new();
    let mut slots = Vec::with_capacity(index.slots.len());
    {
        let mut f = std::io::BufWriter::new(File::create(&tmp)?);
        for &old in &index.slots {
            let next = moved.len() as u32;
            let new = *moved.entry(old).or_insert(next);
            if new == next {
                let record = index.record_of(old)?;
                hasher.update(&record);
                f.write_all(&record)?;
            }
            slots.push(new);
        }
        f.flush()?;
        f.get_ref().sync_all()?;
    }
    std::fs::rename(&tmp, dir.join(head.vectors()))?;
    let mut delta = Delta {
        tip: index.tip,
        slots: moved.len() as u32,
        sum: hasher.finalize().to_hex().to_string(),
        ..Delta::default()
    };
    for (path, h) in &index.files {
        let rows = FileRows {
            h: h.clone(),
            c: Vec::new(),
        };
        delta.files.insert(path.clone(), Some(rows));
    }
    for (item, &slot) in index.items.iter().zip(&slots) {
        match item.k {
            ItemKind::Code => {
                if let Some(Some(rows)) = delta.files.get_mut(&item.p) {
                    rows.c.push((item.s, item.e, item.x.clone(), slot));
                }
            }
            ItemKind::Change => {
                delta.cards.insert(item.t, (item.x.clone(), slot));
            }
        }
    }
    let line = journal_line(&delta)?;
    write_atomic(&dir.join(head.journal()), &line)?;
    write_head(dir, &head)?;
    remove_other_generations(dir, &head);
    index.vectors = Arc::new(File::open(dir.join(head.vectors()))?);
    index.head = head;
    index.slots = slots;
    index.total = delta.slots;
    index.records = 1;
    index.journal_len = line.len() as u64;
    index.held = OnceLock::new();
    Ok(())
}

fn journal_line(delta: &Delta) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(delta).map_err(|e| {
        SearchError(
            tr!(es: "no pude escribir el índice: {e}", en: "could not write the index: {e}"),
        )
    })?;
    line.push(b'\n');
    Ok(line)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn write_head(dir: &Path, head: &Head) -> Result<()> {
    let bytes = serde_json::to_vec(head).map_err(|e| {
        SearchError(
            tr!(es: "no pude escribir el índice: {e}", en: "could not write the index: {e}"),
        )
    })?;
    write_atomic(&dir.join(META_FILE), &bytes)
}

/// The generation `meta.json` names, of any format; 0 with none.
fn generation_in(dir: &Path) -> u64 {
    std::fs::read(dir.join(META_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["generation"].as_u64())
        .unwrap_or(0)
}

fn remove_other_generations(dir: &Path, head: &Head) {
    let keep = [head.vectors(), head.journal()];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("vectors.") || name.starts_with("rows."))
            && !keep.iter().any(|k| *k == *name)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Removes the index in `dir` (the next update builds it from scratch).
pub fn remove(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

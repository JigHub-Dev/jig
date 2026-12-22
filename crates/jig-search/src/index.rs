//! The index on disk: metadata (JSON) plus one contiguous matrix of vectors, updated by content hash.
//!
//! Layout of a directory: `meta.json` (items, file hashes, the name of the matrix, its BLAKE3) and
//! `vectors.<generation>.f32` (little-endian, `rows * dim`). A generation is written whole and then
//! `meta.json` is renamed over the old one, so a reader sees the old index or the new one, never half.
//! A matrix that does not match its checksum, or a `meta.json` that does not parse, is `Damaged`: the
//! caller rebuilds from scratch. Everything in here can be rebuilt from the trunk.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::chunk::{MAX_FILE_BYTES, chunk_text, is_indexable_path};
use crate::embed::{Embedder, Role};
use crate::{Result, SearchError};

const FORMAT_VERSION: u32 = 1;
const META_FILE: &str = "meta.json";
/// Texts embedded per call to the embedder.
const BATCH: usize = 32;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Meta {
    version: u32,
    embedder: String,
    dim: usize,
    generation: u64,
    vectors: String,
    vectors_blake3: String,
    /// Tip of the trunk the code was read at.
    tip: u64,
    /// Every indexable file seen, with the BLAKE3 of its content.
    files: BTreeMap<String, String>,
    items: Vec<Item>,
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

/// An index in memory: the items and the matrix.
#[derive(Debug)]
pub struct Index {
    meta: Meta,
    matrix: Vec<f32>,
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

/// One search result row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    /// Row of the index.
    pub row: usize,
    /// Cosine similarity (vectors are normalized).
    pub score: f32,
}

impl Index {
    /// Rows.
    pub fn rows(&self) -> usize {
        self.meta.items.len()
    }
    /// The items, in row order.
    pub fn items(&self) -> &[Item] {
        &self.meta.items
    }
    /// Tip of the trunk the code was indexed at.
    pub fn tip(&self) -> u64 {
        self.meta.tip
    }
    /// Embedder id the vectors belong to.
    pub fn embedder_id(&self) -> &str {
        &self.meta.embedder
    }
    /// Vector length.
    pub fn dim(&self) -> usize {
        self.meta.dim
    }
    /// Files indexed.
    pub fn file_count(&self) -> usize {
        self.meta.files.len()
    }
    /// How many rows are of `kind`.
    pub fn count(&self, kind: ItemKind) -> usize {
        self.meta.items.iter().filter(|i| i.k == kind).count()
    }
    /// The vector of a row.
    pub fn vector(&self, row: usize) -> &[f32] {
        &self.matrix[row * self.meta.dim..(row + 1) * self.meta.dim]
    }

    /// The `n` rows most similar to `query` (best first), at most `per_file` chunks of one file.
    /// Brute force: one dot product per row over the contiguous matrix.
    pub fn search(
        &self,
        query: &[f32],
        kind: Option<ItemKind>,
        n: usize,
        per_file: usize,
    ) -> Vec<Hit> {
        if n == 0 || query.len() != self.meta.dim {
            return Vec::new();
        }
        let keep = (n * per_file.max(1) * 3).max(64);
        let mut heap: BinaryHeap<Reverse<Scored>> = BinaryHeap::with_capacity(keep + 1);
        for (row, item) in self.meta.items.iter().enumerate() {
            if kind.is_some_and(|k| k != item.k) {
                continue;
            }
            let score = dot(query, self.vector(row));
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
            let item = &self.meta.items[row];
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

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let tail: f32 = ra.iter().zip(rb).map(|(x, y)| x * y).sum();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    acc.iter().sum::<f32>() + tail
}

fn hash_hex(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Reads the index in `dir` if it was built by embedder `embedder_id` with `dim` dimensions.
pub fn load(dir: &Path, embedder_id: &str, dim: usize) -> Loaded {
    let bytes = match std::fs::read(dir.join(META_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return Loaded::Damaged(format!("meta.json: {e}")),
    };
    let meta: Meta = match serde_json::from_slice(&bytes) {
        Ok(m) => m,
        Err(e) => return Loaded::Damaged(format!("meta.json no se entiende: {e}")),
    };
    if meta.version != FORMAT_VERSION || meta.embedder != embedder_id || meta.dim != dim {
        return Loaded::Missing;
    }
    let raw = match std::fs::read(dir.join(&meta.vectors)) {
        Ok(b) => b,
        Err(e) => return Loaded::Damaged(format!("{}: {e}", meta.vectors)),
    };
    if raw.len() != meta.items.len() * dim * 4 {
        return Loaded::Damaged(format!(
            "{} mide {} bytes y debería medir {}",
            meta.vectors,
            raw.len(),
            meta.items.len() * dim * 4
        ));
    }
    if blake3::hash(&raw).to_hex().as_str() != meta.vectors_blake3 {
        return Loaded::Damaged(format!(
            "{} no coincide con su suma de control",
            meta.vectors
        ));
    }
    let matrix = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Loaded::Ready(Index { meta, matrix })
}

enum Src {
    Old(usize),
    New(usize),
}

/// Brings the index in `dir` up to date and writes the new generation.
///
/// `prev` is the index as loaded (ignored when it belongs to another embedder). `files` is every file of
/// the trunk (only indexable ones are used); a file whose hash equals the indexed one is not read.
/// `cards` are the change cards to add or refresh; cards already indexed with the same text, and cards not
/// listed, stay as they are. A chunk or card whose text is already indexed keeps its vector, so only new
/// texts reach the embedder.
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
    let dim = embedder.dim();
    let prev = prev.filter(|p| p.meta.embedder == embedder.id() && p.meta.dim == dim);
    let mut stats = UpdateStats::default();

    let mut old_by_path: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut old_by_key: HashMap<&str, usize> = HashMap::new();
    let mut old_card: HashMap<u64, usize> = HashMap::new();
    if let Some(p) = prev {
        for (row, item) in p.meta.items.iter().enumerate() {
            old_by_key.entry(item.x.as_str()).or_insert(row);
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

    let mut plan: Vec<(Item, Src)> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    let mut text_of_key: HashMap<String, usize> = HashMap::new();
    let mut new_files: BTreeMap<String, String> = BTreeMap::new();

    let mut want = |item: Item, text: Option<&str>, plan: &mut Vec<(Item, Src)>| {
        let src = if let Some(&row) = old_by_key.get(item.x.as_str()) {
            Src::Old(row)
        } else if let Some(&idx) = text_of_key.get(&item.x) {
            Src::New(idx)
        } else {
            texts.push(text.unwrap_or_default().to_string());
            text_of_key.insert(item.x.clone(), texts.len() - 1);
            Src::New(texts.len() - 1)
        };
        plan.push((item, src));
    };

    for f in &sorted {
        new_files.insert(f.path.clone(), f.hash.clone());
        let unchanged = prev.is_some_and(|p| p.meta.files.get(&f.path) == Some(&f.hash));
        if unchanged {
            stats.files_kept += 1;
            for &row in old_by_path.get(f.path.as_str()).into_iter().flatten() {
                let item = prev
                    .map(|p| p.meta.items[row].clone())
                    .unwrap_or_else(|| unreachable!());
                plan.push((item, Src::Old(row)));
            }
            continue;
        }
        stats.files_changed += 1;
        let Some(bytes) = read(&f.path) else { continue };
        if bytes.len() > MAX_FILE_BYTES || bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for chunk in chunk_text(&text) {
            let embedded = format!("{}\n{}", f.path, chunk.text);
            let item = Item {
                k: ItemKind::Code,
                p: f.path.clone(),
                s: chunk.start,
                e: chunk.end,
                t: 0,
                x: hash_hex(&embedded),
            };
            want(item, Some(&embedded), &mut plan);
        }
    }
    if let Some(p) = prev {
        stats.files_removed = p
            .meta
            .files
            .keys()
            .filter(|k| !new_files.contains_key(*k))
            .count();
    }

    let mut by_tx: BTreeMap<u64, &Card> = BTreeMap::new();
    for c in cards {
        by_tx.insert(c.tx, c);
    }
    let mut card_rows: Vec<u64> = old_card.keys().copied().collect();
    card_rows.extend(by_tx.keys().copied());
    card_rows.sort_unstable();
    card_rows.dedup();
    for tx in card_rows {
        let item = match by_tx.get(&tx) {
            Some(c) => Item {
                k: ItemKind::Change,
                p: String::new(),
                s: 0,
                e: 0,
                t: tx,
                x: hash_hex(&c.text),
            },
            None => match old_card
                .get(&tx)
                .and_then(|r| prev.map(|p| p.meta.items[*r].clone()))
            {
                Some(item) => item,
                None => continue,
            },
        };
        let known = old_by_key.contains_key(item.x.as_str());
        if !known && by_tx.contains_key(&tx) {
            stats.cards_new += 1;
        }
        let text = by_tx.get(&tx).map(|c| c.text.as_str());
        want(item, text, &mut plan);
    }

    let total = texts.len();
    let mut new_vectors: Vec<Vec<f32>> = Vec::with_capacity(total);
    progress(0, total);
    for batch in texts.chunks(BATCH) {
        let got = embedder.embed(batch, Role::Passage)?;
        if got.len() != batch.len() || got.iter().any(|v| v.len() != dim) {
            return Err(SearchError(format!(
                "el calculador de vectores {} devolvió vectores que no son de {dim} dimensiones",
                embedder.id()
            )));
        }
        new_vectors.extend(got);
        progress(new_vectors.len(), total);
    }
    stats.embedded = total;

    let mut matrix = Vec::with_capacity(plan.len() * dim);
    let mut items = Vec::with_capacity(plan.len());
    for (item, src) in plan {
        match src {
            Src::Old(row) => {
                let p = prev.ok_or_else(|| SearchError("índice previo perdido".into()))?;
                matrix.extend_from_slice(p.vector(row));
                stats.reused += 1;
            }
            Src::New(idx) => matrix.extend_from_slice(&new_vectors[idx]),
        }
        items.push(item);
    }
    stats.rows = items.len();

    let generation = prev.map_or(1, |p| p.meta.generation + 1);
    let mut raw = Vec::with_capacity(matrix.len() * 4);
    for x in &matrix {
        raw.extend_from_slice(&x.to_le_bytes());
    }
    let meta = Meta {
        version: FORMAT_VERSION,
        embedder: embedder.id(),
        dim,
        generation,
        vectors: format!("vectors.{generation}.f32"),
        vectors_blake3: blake3::hash(&raw).to_hex().to_string(),
        tip,
        files: new_files,
        items,
    };
    write_generation(dir, &meta, &raw)?;
    stats.ms = started.elapsed().as_millis() as u64;
    Ok((Index { meta, matrix }, stats))
}

fn write_generation(dir: &Path, meta: &Meta, raw: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let vectors = dir.join(&meta.vectors);
    let tmp = dir.join(format!(".{}.tmp", meta.vectors));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(raw)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &vectors)?;
    let tmp_meta = dir.join(".meta.json.tmp");
    std::fs::write(
        &tmp_meta,
        serde_json::to_vec(meta)
            .map_err(|e| SearchError(format!("no pude escribir el índice: {e}")))?,
    )?;
    std::fs::rename(&tmp_meta, dir.join(META_FILE))?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("vectors.") && *name != *meta.vectors {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Removes the index in `dir` (the next update builds it from scratch).
pub fn remove(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

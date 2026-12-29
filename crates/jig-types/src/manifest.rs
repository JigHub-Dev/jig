// lang:file

use crate::tr;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::error::{ErrorCode, JigError};
use crate::hash::Hash;
use crate::model::{Entry, EntryKind};
use crate::name::name_key;
use crate::path::RelPath;

/// The full state of a tree: every file and symlink by path.
///
/// Serialization is canonical (sorted keys, no whitespace), so [`Manifest::hash`] is stable. Empty
/// directories are entries of kind [`EntryKind::Dir`]; one that holds something is redundant and is
/// never serialized (see [`Manifest::prune_dirs`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawManifest")]
pub struct Manifest {
    /// Entries by path.
    #[serde(serialize_with = "serialize_entries")]
    pub entries: BTreeMap<RelPath, Entry>,
}

fn serialize_entries<S: serde::Serializer>(
    entries: &BTreeMap<RelPath, Entry>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let redundant = redundant_dirs(entries);
    let mut map = serializer.serialize_map(Some(entries.len() - redundant.len()))?;
    for (path, entry) in entries {
        if !redundant.contains(path) {
            map.serialize_entry(path, entry)?;
        }
    }
    map.end()
}

/// How many bytes each piece of [`Manifest::canonical_pieces`] has, the last one apart.
const PIECE: usize = 64 * 1024;

/// `name` as a JSON string.
fn write_name(out: &mut Vec<u8>, name: &str) {
    if name.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        serde_json::to_writer(out, name).expect("a string always serializes");
        return;
    }
    out.push(b'"');
    out.extend_from_slice(name.as_bytes());
    out.push(b'"');
}

fn write_number(out: &mut Vec<u8>, mut n: u64) {
    let mut digits = [0; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[at..]);
}

/// The `Dir` entries that also have something inside them.
fn redundant_dirs(entries: &BTreeMap<RelPath, Entry>) -> HashSet<&RelPath> {
    let mut out = HashSet::new();
    for (path, entry) in entries {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let prefix = format!("{}/", path.as_str());
        let has_child = entries
            .range::<RelPath, _>((std::ops::Bound::Excluded(path), std::ops::Bound::Unbounded))
            .next()
            .is_some_and(|(next, _)| next.as_str().starts_with(&prefix));
        if has_child {
            out.insert(path);
        }
    }
    out
}

#[derive(Deserialize)]
struct RawManifest {
    entries: BTreeMap<RelPath, Entry>,
}

impl TryFrom<RawManifest> for Manifest {
    type Error = JigError;
    fn try_from(raw: RawManifest) -> Result<Manifest, JigError> {
        Manifest::from_entries(raw.entries)
    }
}

impl Manifest {
    /// An empty manifest.
    pub fn new() -> Manifest {
        Manifest::default()
    }

    /// Builds a manifest and validates it (file/directory clashes). Two names that some disk takes
    /// for one are not refused here: a tree that already holds them must stay readable. What creates
    /// such a pair asks [`Manifest::check_new_names`]; what writes it to disk, [`same_key_pairs`].
    pub fn from_entries(entries: BTreeMap<RelPath, Entry>) -> Result<Manifest, JigError> {
        let mut m = Manifest { entries };
        m.prune_dirs();
        m.validate()?;
        Ok(m)
    }

    /// Drops every empty-directory entry that has something inside it. Call it after joining or
    /// editing `entries` by hand, before comparing or storing the manifest.
    pub fn prune_dirs(&mut self) {
        let redundant: Vec<RelPath> = redundant_dirs(&self.entries).into_iter().cloned().collect();
        for path in redundant {
            self.entries.remove(&path);
        }
    }

    /// Inserts without validating; call [`Manifest::validate`] once the manifest is complete.
    pub fn insert(&mut self, path: RelPath, entry: Entry) -> Option<Entry> {
        self.entries.insert(path, entry)
    }

    /// The entry at `path`.
    pub fn get(&self, path: &RelPath) -> Option<&Entry> {
        self.entries.get(path)
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the manifest has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Fails with `InvalidArgument` if a path is both a file and a directory.
    pub fn validate(&self) -> Result<(), JigError> {
        // In order, a path shares most of its directories with the one before, already looked at.
        let mut last = "";
        for path in self.entries.keys() {
            let s = path.as_str();
            let shared = shared_len(last, s);
            last = s;
            for (i, _) in s.match_indices('/').skip_while(|(i, _)| *i < shared) {
                if (self.entries.get(&s[..i])).is_some_and(|e| e.kind != EntryKind::Dir) {
                    return Err(JigError::invalid(format!(
                        "{} is both a file and a directory",
                        &s[..i]
                    ))
                    .with_details(serde_json::json!({"file": &s[..i], "child": s})));
                }
            }
        }
        Ok(())
    }

    /// The canonical serialization: compact JSON with sorted keys. Written by hand, byte for byte what
    /// `serde_json` writes of the manifest: every tree that is stored or named goes through here.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        // What an entry takes besides its path and the digits of its size and mode.
        let fixed = 160;
        let paths: usize = self.entries.keys().map(|p| p.as_str().len()).sum();
        let mut out = Vec::with_capacity(16 + paths + fixed * self.entries.len());
        self.write_canonical(&mut out, |_| {});
        out
    }

    /// The bytes of [`Manifest::canonical_bytes`], handed to `take` in order and in pieces, without
    /// ever holding them all: for who only hashes or counts them.
    pub fn canonical_pieces(&self, mut take: impl FnMut(&[u8])) {
        // The room above a piece is for the entry that crosses its end.
        let mut out = Vec::with_capacity(PIECE + 8 * 1024);
        self.write_canonical(&mut out, |out| {
            while out.len() >= PIECE {
                take(&out[..PIECE]);
                out.drain(..PIECE);
            }
        });
        take(&out);
    }

    /// Writes the canonical JSON at the end of `out`, calling `written` after each entry.
    fn write_canonical(&self, out: &mut Vec<u8>, mut written: impl FnMut(&mut Vec<u8>)) {
        let redundant = redundant_dirs(&self.entries);
        out.extend_from_slice(b"{\"entries\":{");
        let mut first = true;
        for (path, entry) in &self.entries {
            if !redundant.is_empty() && redundant.contains(path) {
                continue;
            }
            if !std::mem::take(&mut first) {
                out.push(b',');
            }
            write_name(out, path.as_str());
            out.extend_from_slice(match entry.kind {
                EntryKind::File { executable: false } => {
                    b":{\"kind\":{\"type\":\"file\",\"executable\":false},\"hash\":\""
                }
                EntryKind::File { executable: true } => {
                    b":{\"kind\":{\"type\":\"file\",\"executable\":true},\"hash\":\""
                }
                EntryKind::Symlink => b":{\"kind\":{\"type\":\"symlink\"},\"hash\":\"",
                EntryKind::Dir => b":{\"kind\":{\"type\":\"dir\"},\"hash\":\"",
            });
            out.extend_from_slice(&entry.hash.hex_digits());
            out.extend_from_slice(b"\",\"size\":");
            write_number(out, entry.size);
            if let Some(mode) = entry.mode {
                out.extend_from_slice(b",\"mode\":");
                write_number(out, mode.into());
            }
            out.push(b'}');
            written(out);
        }
        out.extend_from_slice(b"}}");
    }

    /// The BLAKE3 hash of [`Manifest::canonical_bytes`]; also the manifest's blob hash.
    pub fn hash(&self) -> Hash {
        Hash::of(&self.canonical_bytes())
    }

    /// Parses and validates canonical (or any equivalent) JSON.
    pub fn from_bytes(bytes: &[u8]) -> Result<Manifest, JigError> {
        serde_json::from_slice(bytes)
            .map_err(|e| JigError::new(ErrorCode::Corrupt, format!("invalid manifest: {e}")))
    }
}

/// The names (of files or of directories above them) that some disk takes for one: each with the
/// first spelling seen of its key.
pub fn same_key_pairs<'a>(paths: impl IntoIterator<Item = &'a RelPath>) -> Vec<(&'a str, &'a str)> {
    // A tree of keys, so that each component is keyed once however deep the path is.
    let mut nodes: HashMap<(usize, String), usize> = HashMap::new();
    let mut first: Vec<&'a str> = vec![""];
    let mut listed: HashSet<&'a str> = HashSet::new();
    let mut pairs = Vec::new();
    // The directories of the path before, with their nodes: those this one shares are not keyed again.
    let mut last = "";
    let mut open: Vec<(usize, usize)> = Vec::new();
    for path in paths {
        let path = path.as_str();
        let shared = shared_len(last, path);
        last = path;
        open.retain(|(end, _)| *end < shared);
        let (mut parent, mut start) = open.last().map_or((0, 0), |(end, node)| (*node, end + 1));
        for prefix in prefixes(path).skip(open.len()) {
            let key = name_key(&prefix[start..]);
            let node = *nodes.entry((parent, key)).or_insert_with(|| {
                first.push(prefix);
                first.len() - 1
            });
            if first[node] != prefix && listed.insert(prefix) {
                pairs.push((first[node], prefix));
            }
            if prefix.len() < path.len() {
                open.push((prefix.len(), node));
            }
            (parent, start) = (node, prefix.len() + 1);
        }
    }
    pairs
}

/// Longest path, and longest component of one, that a change may bring in (bytes).
pub const MAX_PATH_BYTES: usize = 4096;
/// See [`MAX_PATH_BYTES`].
pub const MAX_NAME_BYTES: usize = 255;
/// The most components of a new path: matching the ignore rules costs their square.
pub const MAX_PATH_DEPTH: usize = 128;

fn too_long(path: &str) -> bool {
    path.len() > MAX_PATH_BYTES
        || path.split('/').any(|c| c.len() > MAX_NAME_BYTES)
        || path.split('/').nth(MAX_PATH_DEPTH).is_some()
}

/// Refuses a path over [`MAX_PATH_BYTES`], [`MAX_NAME_BYTES`] or [`MAX_PATH_DEPTH`]: asked before
/// the path is matched against any rule.
pub fn check_path_bounds(path: &str) -> Result<(), JigError> {
    if !too_long(path) {
        return Ok(());
    }
    let shown: String = path.chars().take(80).collect();
    Err(JigError::invalid(tr!(es: "la ruta {shown:?}... pasa de {MAX_PATH_BYTES} bytes, un nombre suyo de {MAX_NAME_BYTES}, o tiene más de {MAX_PATH_DEPTH} niveles", en: "path {shown:?}... is over {MAX_PATH_BYTES} bytes, has a name over {MAX_NAME_BYTES}, or has more than {MAX_PATH_DEPTH} levels"
    ))
    .with_details(serde_json::json!({
        "reason": "path_too_long",
        "max_path_bytes": MAX_PATH_BYTES,
        "max_name_bytes": MAX_NAME_BYTES,
        "max_depth": MAX_PATH_DEPTH,
    })))
}

/// How many bytes `a` and `b` share from their start.
fn shared_len(a: &str, b: &str) -> usize {
    let same = |(x, y): &(u8, u8)| x == y;
    a.bytes().zip(b.bytes()).take_while(same).count()
}

fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .map(|(i, _)| &path[..i])
        .chain(std::iter::once(path))
}

/// The refusal to write `a` and `b` to a disk that takes them for one.
pub fn merged_on_disk(a: &str, b: &str) -> JigError {
    JigError::new(
        ErrorCode::CaseCollision,
        tr!(es: "{a:?} y {b:?}: este disco los toma por el mismo nombre y no puede tener los dos; borra o renombra uno (un land con files, sin carpeta)", en: "{a:?} and {b:?}: this disk takes them for the same name and cannot hold both; delete or rename one (a land with files, without a folder)"
        ),
    )
    .with_details(serde_json::json!({"paths": [a, b]}))
}

fn collision(a: &str, b: &str) -> JigError {
    JigError::new(
        ErrorCode::CaseCollision,
        tr!(es: "{a:?} y {b:?} son el mismo nombre en algunos discos: borra o renombra uno", en: "{a:?} and {b:?} are the same name on some disks: delete or rename one"),
    )
    .with_details(serde_json::json!({"paths": [a, b]}))
}

/// Every name a tree holds, kept up to date change by change, to tell in time proportional to the
/// change whether it could bring in what [`Manifest::validate`] or [`Manifest::check_new_names`]
/// refuse. It only points: the one that refuses, with its words, is still the whole check.
#[derive(Debug, Default)]
pub struct NameIndex {
    /// Parent node and key of a component, to its node; 0 is the root.
    nodes: HashMap<(u32, String), u32>,
    /// For each node after the root, the spellings in use and how many paths use each.
    spellings: Vec<Vec<(String, u32)>>,
}

impl NameIndex {
    /// The index of the names of `tree`.
    pub fn of(tree: &Manifest) -> NameIndex {
        let mut index = NameIndex::default();
        for path in tree.entries.keys() {
            index.add(path.as_str());
        }
        index
    }

    /// The node of each prefix of `path`, made if missing.
    fn walk<'a>(&mut self, path: &'a str) -> Vec<(usize, &'a str)> {
        let (mut parent, mut start) = (0u32, 0);
        let mut out = Vec::new();
        for prefix in prefixes(path) {
            let key = name_key(&prefix[start..]);
            let spellings = &mut self.spellings;
            parent = *self.nodes.entry((parent, key)).or_insert_with(|| {
                spellings.push(Vec::new());
                spellings.len() as u32
            });
            out.push((parent as usize - 1, prefix));
            start = prefix.len() + 1;
        }
        out
    }

    fn add(&mut self, path: &str) {
        for (node, prefix) in self.walk(path) {
            match self.spellings[node].iter_mut().find(|(s, _)| s == prefix) {
                Some((_, n)) => *n += 1,
                None => self.spellings[node].push((prefix.to_string(), 1)),
            }
        }
    }

    fn remove(&mut self, path: &str) {
        for (node, prefix) in self.walk(path) {
            let held = &mut self.spellings[node];
            if let Some(at) = held.iter().position(|(s, _)| s == prefix) {
                held[at].1 -= 1;
                if held[at].1 == 0 {
                    held.swap_remove(at);
                }
            }
        }
    }

    /// Takes a change: the paths that left the tree and the ones new to it. `true` when one of the
    /// new ones is too long, uses a reserved name or spells in a second way a name in use.
    pub fn apply<'a>(
        &mut self,
        removed: impl IntoIterator<Item = &'a RelPath>,
        added: impl IntoIterator<Item = &'a RelPath>,
    ) -> bool {
        let added: Vec<&RelPath> = added.into_iter().collect();
        // The spellings the tree had before the change: those are not new.
        let mut had = HashSet::new();
        for path in &added {
            for (node, prefix) in self.walk(path.as_str()) {
                if self.spellings[node].iter().any(|(s, _)| s == prefix) {
                    had.insert(prefix);
                }
            }
        }
        for path in removed {
            self.remove(path.as_str());
        }
        for path in &added {
            self.add(path.as_str());
        }
        let mut suspicious = false;
        for path in added {
            suspicious |= too_long(path.as_str()) || path.reaches_rename_temp();
            for (node, prefix) in self.walk(path.as_str()) {
                suspicious |= !had.contains(prefix) && self.spellings[node].len() > 1;
            }
        }
        suspicious
    }
}

impl Manifest {
    /// Whether one of `paths`, entries of this tree, is below a file, or is a file with entries
    /// below it: what [`Manifest::validate`] refuses, asked only of what changed.
    pub fn clashes_at<'a>(&self, paths: impl IntoIterator<Item = &'a RelPath>) -> bool {
        paths.into_iter().any(|path| {
            let Some(entry) = self.entries.get(path) else {
                return false;
            };
            let s = path.as_str();
            let below_a_file = s.match_indices('/').any(|(i, _)| {
                RelPath::new(&s[..i])
                    .ok()
                    .and_then(|p| self.entries.get(&p))
                    .is_some_and(|e| e.kind != EntryKind::Dir)
            });
            if below_a_file || entry.kind == EntryKind::Dir {
                return below_a_file;
            }
            let prefix = format!("{s}/");
            self.entries
                .range::<RelPath, _>((std::ops::Bound::Excluded(path), std::ops::Bound::Unbounded))
                .take_while(|(next, _)| next.as_str().starts_with(s))
                .any(|(next, _)| next.as_str().starts_with(&prefix))
        })
    }
}

/// Fails with `CaseCollision`, naming both, when two paths (or two of their directory prefixes) are
/// one name on some disk.
pub fn check_case_collisions<'a>(
    paths: impl IntoIterator<Item = &'a RelPath>,
) -> Result<(), JigError> {
    match same_key_pairs(paths).first() {
        Some((a, b)) => Err(collision(a, b)),
        None => Ok(()),
    }
}

/// The spellings an outside source uses for the files it has, so that two of them that are one
/// [`RelPath`] (they differ only in Unicode normalization) are refused instead of one replacing the
/// other.
#[derive(Debug, Default)]
pub struct Spellings(HashMap<String, String>);

impl Spellings {
    /// Takes a file the source has under `raw`.
    pub fn add(&mut self, raw: &str) -> Result<(), JigError> {
        let key: String = raw.nfc().collect();
        match self.0.get(&key) {
            Some(had) if had != raw => Err(spelling_collision(had, raw)),
            Some(_) => Ok(()),
            None => {
                self.0.insert(key, raw.to_string());
                Ok(())
            }
        }
    }

    /// The source no longer has the file `raw`.
    pub fn remove(&mut self, raw: &str) {
        let key: String = raw.nfc().collect();
        if self.0.get(&key).is_some_and(|had| had == raw) {
            self.0.remove(&key);
        }
    }
}

/// The refusal of two files whose paths are one once normalized.
pub fn spelling_collision(a: &str, b: &str) -> JigError {
    let form = |p: &str| {
        if p.nfc().eq(p.chars()) {
            "NFC"
        } else if p.nfd().eq(p.chars()) {
            "NFD"
        } else {
            "mezcla"
        }
    };
    JigError::new(
        ErrorCode::CaseCollision,
        tr!(es: "{a:?} ({}) y {b:?} ({}) son la misma ruta para jig, solo cambia la normalización Unicode: borra o renombra una", en: "{a:?} ({}) and {b:?} ({}) are the same path for jig, only the Unicode normalization differs: delete or rename one",
            form(a),
            form(b)
        ),
    )
    .with_details(serde_json::json!({"reason": "unicode_normalization", "paths": [a, b]}))
}

impl Manifest {
    /// Whether [`Manifest::check_new_names`] could refuse this tree, so `before` is worth loading.
    pub fn has_questionable_names(&self) -> bool {
        self.entries
            .keys()
            .any(|p| too_long(p.as_str()) || p.reaches_rename_temp())
            || !same_key_pairs(self.entries.keys()).is_empty()
    }

    /// What a change from `before` to this tree may not do: put a second spelling of a name, or a
    /// path too long for a disk. What `before` already held may stay (or lose one of a pair).
    pub fn check_new_names(&self, before: &Manifest) -> Result<(), JigError> {
        let mut held = before.entries.keys().peekable();
        let new: Vec<&RelPath> = (self.entries.keys())
            .filter(|path| {
                while held.next_if(|had| had < path).is_some() {}
                held.peek() != Some(path)
            })
            .collect();
        // Every name was there already, and those above it.
        if new.is_empty() {
            return Ok(());
        }
        if let Some(long) = new.iter().find(|p| too_long(p.as_str())) {
            check_path_bounds(long.as_str())?;
        }
        if let Some(temp) = new.iter().find(|p| p.reaches_rename_temp()) {
            return Err(JigError::invalid(
                tr!(es: "la ruta {:?} usa un nombre que jig reserva para renombrar directorios: cámbialo", en: "path {:?} uses a name that jig reserves for renaming directories: change it",
                    temp.as_str()
                ),
            ));
        }
        let pairs = same_key_pairs(self.entries.keys());
        if pairs.is_empty() {
            return Ok(());
        }
        let had: HashSet<&str> = before
            .entries
            .keys()
            .flat_map(|p| prefixes(p.as_str()))
            .collect();
        match pairs
            .into_iter()
            .find(|(a, b)| !had.contains(a) || !had.contains(b))
        {
            Some((a, b)) => Err(collision(a, b)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EntryKind;

    fn p(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn file(n: u8) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: Hash([n; 32]),
            size: n as u64,
        }
    }

    #[test]
    fn a_path_over_its_length_name_or_depth_is_refused() {
        let name = "n".repeat(MAX_NAME_BYTES);
        let deep = vec!["d"; MAX_PATH_DEPTH].join("/");
        for fits in [name.clone(), deep.clone()] {
            check_path_bounds(&fits).unwrap();
        }
        let long = vec![name.as_str(); MAX_PATH_BYTES / MAX_NAME_BYTES + 1].join("/");
        for over in [format!("{name}n"), format!("{deep}/d"), long] {
            let e = check_path_bounds(&over).unwrap_err();
            assert_eq!(e.details["reason"], "path_too_long", "{e:?}");
        }
    }

    fn manifest(paths: &[&str]) -> Manifest {
        let mut m = Manifest::new();
        for (i, s) in paths.iter().enumerate() {
            m.insert(p(s), file(i as u8));
        }
        m
    }

    /// [`same_key_pairs`], [`Manifest::validate`] and [`Manifest::check_new_names`] against the same
    /// answers without what they skip.
    #[test]
    fn what_the_checks_of_a_tree_skip_changes_no_answer() {
        fn pairs<'a>(paths: impl IntoIterator<Item = &'a RelPath>) -> Vec<(&'a str, &'a str)> {
            let mut first: HashMap<String, &str> = HashMap::new();
            let mut listed = HashSet::new();
            let mut pairs = Vec::new();
            for prefix in paths.into_iter().flat_map(|p| prefixes(p.as_str())) {
                let key: Vec<String> = prefix.split('/').map(name_key).collect();
                let seen = *first.entry(key.join("/")).or_insert(prefix);
                if seen != prefix && listed.insert(prefix) {
                    pairs.push((seen, prefix));
                }
            }
            pairs
        }
        fn invalid(tree: &Manifest) -> Option<String> {
            let is_file = |s: &str| {
                let found = tree.entries.iter().find(|(p, _)| p.as_str() == s);
                found.is_some_and(|(_, e)| e.kind != EntryKind::Dir)
            };
            let mut above = (tree.entries.keys())
                .flat_map(|p| prefixes(p.as_str()).filter(move |s| *s != p.as_str()));
            let clash = above.find(|s| is_file(s));
            clash.map(|s| format!("{s} is both a file and a directory"))
        }
        fn refused(tree: &Manifest, before: &Manifest) -> Option<String> {
            let had: HashSet<&str> = (before.entries.keys())
                .flat_map(|p| prefixes(p.as_str()))
                .collect();
            (pairs(tree.entries.keys()).into_iter())
                .find(|(a, b)| !had.contains(a) || !had.contains(b))
                .map(|(a, b)| collision(a, b).message)
        }
        let parts = [
            "a", "A", "ab", "a-b", "a.b", "b", "B", "\u{e9}", "\u{c9}", "z",
        ];
        let mut seed = 11u64;
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let (mut clashes, mut bad) = (0, 0);
        for _ in 0..6000 {
            let mut before = Manifest::new();
            let mut next = Manifest::new();
            for _ in 0..roll(9) {
                let depth = 1 + roll(4);
                let path: Vec<&str> = (0..depth).map(|_| parts[roll(parts.len())]).collect();
                let mut entry = file(1);
                if roll(4) == 0 {
                    entry.kind = EntryKind::Dir;
                }
                let into = roll(3);
                if into != 1 {
                    before.insert(p(&path.join("/")), entry);
                }
                if into != 2 {
                    next.insert(p(&path.join("/")), entry);
                }
            }
            let names: Vec<&RelPath> = next.entries.keys().collect();
            assert_eq!(
                same_key_pairs(names.iter().copied()),
                pairs(names.iter().copied())
            );
            // They need not come in order.
            let back = || names.iter().rev().copied();
            assert_eq!(same_key_pairs(back()), pairs(back()));
            let said = next.validate().err().map(|e| e.message);
            bad += usize::from(said.is_some());
            assert_eq!(said, invalid(&next), "{next:?}");
            let said = next.check_new_names(&before).err().map(|e| e.message);
            clashes += usize::from(said.is_some());
            assert_eq!(said, refused(&next, &before), "{before:?} -> {next:?}");
        }
        assert!(clashes > 500 && bad > 500, "{clashes} {bad}");
    }

    #[test]
    fn what_the_name_index_lets_pass_the_whole_check_accepts() {
        let names = [
            "a", "A", "a/b", "A/b", "a/B", "b", "b/c/d", "B/c", "c.d", "C.D", "e\u{301}", "\u{e9}",
        ];
        let mut seed = 7u64;
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..4000 {
            let mut before = Manifest::new();
            for _ in 0..roll(5) {
                before.insert(p(names[roll(names.len())]), file(1));
            }
            let mut next = before.clone();
            for _ in 0..1 + roll(3) {
                let path = p(names[roll(names.len())]);
                if next.entries.remove(&path).is_none() {
                    next.insert(path, file(2));
                }
            }
            let removed = before
                .entries
                .keys()
                .filter(|k| !next.entries.contains_key(*k));
            let added: Vec<&RelPath> = (next.entries.keys())
                .filter(|k| !before.entries.contains_key(*k))
                .collect();
            let flagged = NameIndex::of(&before).apply(removed, added.iter().copied());
            if next.check_new_names(&before).is_err() {
                assert!(flagged, "{before:?} -> {next:?}");
            }
            if before.validate().is_ok() {
                assert_eq!(
                    next.clashes_at(added.iter().copied()),
                    next.validate().is_err(),
                    "{before:?} -> {next:?}"
                );
            }
        }
    }

    #[test]
    fn canonical_form_is_sorted_and_compact() {
        let a = manifest(&["b", "a/z", "a"]);
        // Insertion order must not matter.
        let mut b = Manifest::new();
        b.insert(p("a"), file(2));
        b.insert(p("a/z"), file(1));
        b.insert(p("b"), file(0));
        assert_eq!(a.canonical_bytes(), b.canonical_bytes());
        let s = String::from_utf8(a.canonical_bytes()).unwrap();
        assert!(!s.contains(' ') && !s.contains('\n'));
        assert!(s.find("\"a\"").unwrap() < s.find("\"a/z\"").unwrap());
        assert!(s.find("\"a/z\"").unwrap() < s.find("\"b\"").unwrap());
    }

    #[test]
    fn canonical_bytes_are_pinned() {
        let mut m = Manifest::new();
        m.insert(
            p("x"),
            Entry {
                mode: None,
                kind: EntryKind::File { executable: true },
                hash: Hash([0xab; 32]),
                size: 5,
            },
        );
        m.insert(
            p("l"),
            Entry {
                mode: None,
                kind: EntryKind::Symlink,
                hash: Hash([0x01; 32]),
                size: 1,
            },
        );
        let expected = format!(
            "{{\"entries\":{{\"l\":{{\"kind\":{{\"type\":\"symlink\"}},\"hash\":\"{}\",\"size\":1}},\"x\":{{\"kind\":{{\"type\":\"file\",\"executable\":true}},\"hash\":\"{}\",\"size\":5}}}}}}",
            "01".repeat(32),
            "ab".repeat(32)
        );
        assert_eq!(String::from_utf8(m.canonical_bytes()).unwrap(), expected);
    }

    #[test]
    fn the_canonical_bytes_are_those_of_serde_json() {
        let mut seed = 5u64;
        let mut roll = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 20) % n
        };
        let letters: Vec<char> = "ab.-_ \"\\'<&{}:,\u{1}\u{8}\u{9}\u{a}\u{c}\u{d}\u{1f}\u{7f}\u{80}\u{e9}\u{2028}\u{1f600}"
            .chars()
            .collect();
        let sizes = [
            0,
            1,
            9,
            10,
            4096,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ];
        let (mut escaped, mut dirs) = (0, 0);
        for _ in 0..3000 {
            let mut tree = Manifest::new();
            for _ in 0..roll(9) {
                let part = |roll: &mut dyn FnMut(u64) -> u64| -> String {
                    (0..1 + roll(4))
                        .map(|_| letters[roll(letters.len() as u64) as usize])
                        .collect()
                };
                let name = (0..1 + roll(3))
                    .map(|_| part(&mut roll))
                    .collect::<Vec<_>>()
                    .join("/");
                // Names that no path takes are for another test.
                let Ok(path) = RelPath::new(&name) else {
                    continue;
                };
                escaped += usize::from(path.as_str().contains(['"', '\\', '\n']));
                if roll(4) == 0 {
                    // It may hold others: then it is left out.
                    if let Some(parent) = path.as_str().rfind('/').map(|i| &path.as_str()[..i]) {
                        dirs += 1;
                        tree.insert(p(parent), Entry::empty_dir());
                    }
                }
                let mut hash = [0; 32];
                hash.iter_mut().for_each(|b| *b = roll(256) as u8);
                let kind = match roll(4) {
                    0 => EntryKind::File { executable: true },
                    1 => EntryKind::Symlink,
                    2 => EntryKind::Dir,
                    _ => EntryKind::File { executable: false },
                };
                let entry = Entry {
                    kind,
                    hash: Hash(hash),
                    size: sizes[roll(sizes.len() as u64) as usize],
                    mode: [None, Some(0), Some(0o600), Some(u16::MAX)][roll(4) as usize],
                };
                tree.insert(path, entry);
            }
            let plain = serde_json::to_vec(&tree).unwrap();
            assert_eq!(tree.canonical_bytes(), plain, "{tree:?}");
            assert_eq!(tree.hash(), Hash::of(&plain));
        }
        assert!(escaped > 300 && dirs > 300, "{escaped} {dirs}");
    }

    #[test]
    fn hash_is_stable_and_sensitive() {
        let a = manifest(&["a", "b"]);
        assert_eq!(a.hash(), a.clone().hash());
        assert_eq!(a.hash(), Hash::of(&a.canonical_bytes()));
        let mut b = a.clone();
        b.insert(p("c"), file(9));
        assert_ne!(a.hash(), b.hash());
        let mut c = a.clone();
        c.insert(p("a"), file(200));
        assert_ne!(a.hash(), c.hash());
    }

    #[test]
    fn empty_manifest_round_trips() {
        let m = Manifest::new();
        assert_eq!(m.canonical_bytes(), br#"{"entries":{}}"#);
        assert_eq!(Manifest::from_bytes(&m.canonical_bytes()).unwrap(), m);
    }

    #[test]
    fn round_trip() {
        let m = manifest(&["a/b/c", "a/d", "e"]);
        assert_eq!(Manifest::from_bytes(&m.canonical_bytes()).unwrap(), m);
    }

    #[test]
    fn case_collisions_are_detected() {
        let e = manifest(&["a/File.txt", "a/file.txt"])
            .check_new_names(&Manifest::new())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::CaseCollision);
        let e = manifest(&["Dir/x", "dir/y"])
            .check_new_names(&Manifest::new())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::CaseCollision);
        let e = manifest(&["Dir", "dir/y"])
            .check_new_names(&Manifest::new())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::CaseCollision);
        manifest(&["a/x", "a/y", "b/x"]).validate().unwrap();
    }

    #[test]
    fn unicode_case_folding() {
        let e = manifest(&["\u{c9}.txt", "\u{e9}.txt"])
            .check_new_names(&Manifest::new())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::CaseCollision);
    }

    #[test]
    fn helper_works_on_any_iterator() {
        let v = [p("A"), p("a")];
        assert_eq!(
            check_case_collisions(&v).unwrap_err().code,
            ErrorCode::CaseCollision
        );
        assert!(check_case_collisions(&[p("a"), p("b")]).is_ok());
    }

    #[test]
    fn file_and_directory_clash() {
        let e = manifest(&["a", "a/b"]).validate().unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
    }

    #[test]
    fn a_tree_that_holds_a_pair_is_read_and_only_a_new_pair_is_refused() {
        let old = manifest(&["gro\u{1e9e}/a", "gross/b", "x"]);
        let read = Manifest::from_bytes(&old.canonical_bytes()).unwrap();
        assert_eq!(read, old);
        read.validate().unwrap();
        old.check_new_names(&old).unwrap();
        // Deleting one of the two, renaming it, or adding under a spelling already there.
        for ok in [
            &["gross/b", "x"][..],
            &["gro\u{1e9e}/a", "other/b", "x"],
            &["gro\u{1e9e}/a", "gross/b", "gross/c", "x"],
        ] {
            manifest(ok).check_new_names(&old).unwrap();
        }
        // A third spelling, a second one of another name, or a rename into another spelling.
        for bad in [
            &["gro\u{1e9e}/a", "gross/b", "GROSS/c", "x"][..],
            &["gro\u{1e9e}/a", "gross/b", "x", "X"],
            &["GROSS/a", "gross/b", "x"],
        ] {
            let e = manifest(bad).check_new_names(&old).unwrap_err();
            assert_eq!(e.code, ErrorCode::CaseCollision, "{bad:?}");
        }
    }

    #[test]
    fn long_paths_are_refused_only_when_they_enter() {
        let long = "n".repeat(MAX_NAME_BYTES + 1);
        let deep = vec!["\u{e9}"; 2000].join("/");
        for path in [long.as_str(), deep.as_str()] {
            let tree = manifest(&[path]);
            assert!(tree.has_questionable_names());
            let e = tree.check_new_names(&Manifest::new()).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidArgument);
            tree.check_new_names(&tree).unwrap();
            assert_eq!(Manifest::from_bytes(&tree.canonical_bytes()).unwrap(), tree);
        }
    }

    #[test]
    fn a_deep_path_is_not_quadratic() {
        let tree = manifest(&[&vec!["\u{e9}"; 8000].join("/")]);
        let started = std::time::Instant::now();
        assert!(same_key_pairs(tree.entries.keys()).is_empty());
        assert!(started.elapsed().as_secs() < 2, "{:?}", started.elapsed());
    }

    #[test]
    fn only_what_a_disk_takes_for_one_collides() {
        for (a, b, refused) in [
            ("\u{2764}.png", "\u{2764}\u{fe0f}.png", false),
            ("\u{1f468}\u{200d}\u{1f469}", "\u{1f468}\u{1f469}", false),
            ("co\u{ad}op", "coop", false),
            ("\u{645}\u{200c}\u{647}", "\u{645}\u{647}", false),
            ("Ma\u{df}e", "Masse", true),
            // Fail closed: NTFS maps the dotless i to I.
            ("\u{131}", "i", true),
        ] {
            let tree = manifest(&[a, b]);
            assert_eq!(
                !same_key_pairs(tree.entries.keys()).is_empty(),
                refused,
                "{a:?} {b:?}"
            );
        }
    }

    #[test]
    fn deserialization_validates() {
        let h = "00".repeat(32);
        let bad_path = format!(
            "{{\"entries\":{{\"../x\":{{\"kind\":{{\"type\":\"symlink\"}},\"hash\":\"{h}\",\"size\":1}}}}}}"
        );
        assert_eq!(
            Manifest::from_bytes(bad_path.as_bytes()).unwrap_err().code,
            ErrorCode::Corrupt
        );
        assert!(Manifest::from_bytes(b"not json").is_err());
    }

    #[test]
    fn accessors() {
        let m = manifest(&["a"]);
        assert_eq!(m.len(), 1);
        assert!(!m.is_empty());
        assert!(m.get(&p("a")).is_some());
        assert!(m.get(&p("b")).is_none());
        assert!(Manifest::new().is_empty());
    }

    #[test]
    fn names_the_disk_folds_together_collide() {
        for (a, b) in [
            ("\u{17f}", "s/x"),
            ("\u{df}", "SS/x"),
            ("A", "a/x"),
            ("gro\u{1e9e}/n", "gross/l"),
            ("gro\u{1e9e}", "gro\u{df}/x"),
            ("\u{131}", "I"),
            ("\u{212b}", "\u{e5}/x"),
        ] {
            assert!(check_case_collisions([&p(a), &p(b)]).is_err(), "{a} {b}");
        }
    }

    #[test]
    fn empty_dirs_are_entries_and_redundant_ones_never_reach_the_bytes() {
        let mut m = Manifest::new();
        m.insert(p("a/vacio"), Entry::empty_dir());
        m.insert(p("a/f.txt"), file(1));
        m.insert(p("b"), Entry::empty_dir());
        // `a/vacio` is a real empty dir; give `b` a child and it becomes redundant.
        m.insert(p("b/x"), file(2));
        m.validate().unwrap();
        let back = Manifest::from_bytes(&m.canonical_bytes()).unwrap();
        assert!(back.get(&p("b")).is_none() && back.get(&p("b/x")).is_some());
        assert!(back.get(&p("a/vacio")).is_some());
        let mut pruned = m.clone();
        pruned.prune_dirs();
        assert_eq!(pruned, back);
        assert_eq!(m.hash(), back.hash());
        // A directory entry never excuses a file that sits where a directory should be.
        let mut bad = Manifest::new();
        bad.insert(p("f"), file(1));
        bad.insert(p("f/dentro"), Entry::empty_dir());
        assert!(bad.validate().is_err());
    }
}

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use jig_fs::WriteOptions;
use jig_types::{EntryKind, Hash, Manifest, RelPath, Result};

use crate::apply::ApplyOutcome;
use crate::warm::{is_racy, now_ns};

use crate::rules::is_blocked_path;
use crate::warm::Warm;
use serde::{Deserialize, Serialize};

const CACHE_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheEntry {
    pub(crate) mtime_ns: i64,
    pub(crate) ctime_ns: i64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    pub(crate) hash: Hash,
    /// The times were too recent to prove the file unchanged (see `warm`): read it again next time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) racy: bool,
}

/// Per-folder cache `path -> (mtime_ns, ctime_ns, inode, size, hash)` that lets a scan skip files that
/// did not change. The change time and the inode catch a file replaced by another of the same size
/// whose modification time was restored (`touch -r`, `cp -p`, reproducible builds).
///
/// The caller decides where it lives: [`StatCache::load`] and [`StatCache::save`] take the file path.
/// The cache never decides anything alone: a stale or lost cache only makes the next scan read more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatCache {
    version: u32,
    files: BTreeMap<String, CacheEntry>,
    /// The file on disk already says what `files` says (not part of the cache's identity).
    #[serde(skip)]
    clean: Clean,
    /// Entries put or removed since the file on disk was read or written.
    #[serde(skip)]
    unsaved: Unsaved,
    /// What the last scan saw, kept in memory only (never part of the cache's identity).
    #[serde(skip)]
    pub(crate) warm: WarmSlot,
    /// How many scans walked the whole folder and how many only listed some directories again.
    #[serde(skip)]
    pub(crate) walks: Walks,
    /// The most new content one scan may bring into the store.
    #[serde(skip)]
    pub(crate) intake: Limit,
    /// The most files and links one scan may find.
    #[serde(skip)]
    pub(crate) entries: Limit,
    /// The project stops no `.env` or key file in a photo.
    #[serde(skip)]
    pub(crate) lets_secrets: Setting,
    #[serde(skip)]
    pub(crate) hash_only: Setting,
    /// The `.env` and key files the trunk already holds: taken as they are.
    #[serde(skip)]
    pub(crate) held: Held,
}

/// Security-named entries the caller vouches for, as `path -> (is a link, content)`; never part of
/// the cache's identity.
#[derive(Debug, Clone, Default)]
pub(crate) struct Held(pub(crate) HashMap<String, Vec<(bool, Hash)>>);

impl PartialEq for Held {
    fn eq(&self, _: &Held) -> bool {
        true
    }
}

impl Eq for Held {}

/// A setting of the caller, never part of the cache's identity.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Limit(pub(crate) Option<u64>);

impl PartialEq for Limit {
    fn eq(&self, _: &Limit) -> bool {
        true
    }
}

impl Eq for Limit {}

/// A setting of the caller, never part of the cache's identity; off unless the caller says.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Setting(pub(crate) bool);

impl PartialEq for Setting {
    fn eq(&self, _: &Setting) -> bool {
        true
    }
}

impl Eq for Setting {}

/// Counters that never make two caches differ: `(full walks, partial listings)`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Walks(pub(crate) u64, pub(crate) u64);

impl PartialEq for Walks {
    fn eq(&self, _: &Walks) -> bool {
        true
    }
}

impl Eq for Walks {}

/// The warm state of the last scan; never makes two caches differ.
#[derive(Debug, Clone, Default)]
pub(crate) struct WarmSlot(pub(crate) Option<Warm>);

impl PartialEq for WarmSlot {
    fn eq(&self, _: &WarmSlot) -> bool {
        true
    }
}

impl Eq for WarmSlot {}

/// A count that never makes two caches differ.
#[derive(Debug, Clone, Copy, Default)]
struct Unsaved(usize);

impl PartialEq for Unsaved {
    fn eq(&self, _: &Unsaved) -> bool {
        true
    }
}

impl Eq for Unsaved {}

/// A flag that never makes two caches differ.
#[derive(Debug, Clone, Copy, Default)]
struct Clean(bool);

impl PartialEq for Clean {
    fn eq(&self, _: &Clean) -> bool {
        true
    }
}

impl Eq for Clean {}

impl Default for StatCache {
    fn default() -> StatCache {
        StatCache::new()
    }
}

impl StatCache {
    /// An empty cache.
    pub fn new() -> StatCache {
        StatCache {
            version: CACHE_VERSION,
            files: BTreeMap::new(),
            clean: Clean(false),
            unsaved: Unsaved(0),
            warm: WarmSlot::default(),
            walks: Walks::default(),
            intake: Limit::default(),
            entries: Limit::default(),
            lets_secrets: Setting::default(),
            hash_only: Setting::default(),
            held: Held::default(),
        }
    }

    /// From now on a scan with this cache refuses, before storing them, more than `bytes` of
    /// contents the store does not hold.
    pub fn set_intake_limit(&mut self, bytes: Option<u64>) {
        self.intake = Limit(bytes);
    }

    /// From now on a scan with this cache takes `.env` and key files like any other (`true`), or
    /// fails with `BlockedPath` on one that is not ignored (`false`, the default).
    pub fn set_lets_secrets(&mut self, lets: bool) {
        self.lets_secrets = Setting(lets);
    }

    /// From now on a scan with this cache only reads: it hashes what it finds and stores none of
    /// it, for looking at a folder on a disk with no room. What it answers names contents the store
    /// may not have, so neither it nor this cache is to be kept.
    pub fn set_hash_only(&mut self) {
        self.hash_only = Setting(true);
    }

    /// From now on a scan with this cache takes a `.env` or key file whose content one of `trees`
    /// holds at that path: what is already in the trunk never stops a folder. A new one, or a
    /// changed one, is still refused. Replaces what an earlier call said.
    pub fn set_held_secrets(&mut self, trees: &[&Manifest]) {
        self.held.0.clear();
        for tree in trees {
            for (path, entry) in &tree.entries {
                if is_blocked_path(path) {
                    let held = self.held.0.entry(path.as_str().to_string()).or_default();
                    held.push((entry.kind == EntryKind::Symlink, entry.hash));
                }
            }
        }
    }

    /// From now on a full walk with this cache stops, before storing what is left, once it finds
    /// more than `max` files and links.
    pub fn set_entry_limit(&mut self, max: Option<u64>) {
        self.entries = Limit(max);
    }

    /// Loads the cache at `path`; a missing, unreadable-as-JSON or other-version file gives an empty cache.
    pub fn load(path: &Path) -> Result<StatCache> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(StatCache::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(serde_json::from_slice::<StatCache>(&bytes)
            .ok()
            .filter(|c| c.version == CACHE_VERSION)
            .map(|mut c| {
                c.clean = Clean(true);
                c
            })
            .unwrap_or_default())
    }

    /// Saves the cache to `path` atomically (temporary file in the same directory, then rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec(self)?;
        jig_fs::write_atomic(
            path,
            &bytes,
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        )?;
        Ok(())
    }

    /// [`StatCache::save`] unless nothing changed since the cache was loaded or last saved (a scan of
    /// an unchanged folder rewrites nothing). Only for the path the cache was loaded from.
    pub fn save_if_changed(&mut self, path: &Path) -> Result<()> {
        if self.clean.0 && path.exists() {
            return Ok(());
        }
        self.save(path)?;
        self.clean = Clean(true);
        self.unsaved = Unsaved(0);
        Ok(())
    }

    /// Whether the cache holds something the file on disk does not.
    pub fn is_dirty(&self) -> bool {
        !self.clean.0
    }

    /// How many entries changed since the file on disk was read or written: what a scan that loads
    /// that file would have to read again.
    pub fn unsaved(&self) -> usize {
        self.unsaved.0
    }

    /// Number of cached files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether the cache has no entries.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub(crate) fn lookup(&self, rel: &str, st: &jig_fs::Stat) -> Option<Hash> {
        self.files
            .get(rel)
            .filter(|e| {
                e.mtime_ns == st.mtime_ns
                    && e.ctime_ns == st.ctime_ns
                    && e.ino == st.ino
                    && e.size == st.size
                    && !e.racy
            })
            .map(|e| e.hash)
    }

    /// Takes what [`crate::apply_with`] just wrote, so that the next scan does not read it again. A
    /// file whose times are still too recent to prove it unchanged is left to be read.
    pub fn seed(&mut self, done: &ApplyOutcome) {
        self.seed_stamps(&done.stamps);
    }

    /// [`StatCache::seed`] for files placed by other means than an apply: each with the hash of its
    /// content and how the disk shows the file itself, looked at after it was written.
    pub fn seed_stamps(&mut self, stamps: &[(RelPath, Hash, jig_fs::Stat)]) {
        let now = now_ns();
        for (path, hash, st) in stamps {
            if !is_racy(now, st) {
                self.put_entry(
                    path.as_str().to_string(),
                    CacheEntry {
                        mtime_ns: st.mtime_ns,
                        ctime_ns: st.ctime_ns,
                        ino: st.ino,
                        size: st.size,
                        hash: *hash,
                        racy: false,
                    },
                );
            }
        }
    }

    /// Forgets what the last scan saw (the folder was released); the per-file cache stays.
    pub fn drop_warm(&mut self) {
        self.warm = WarmSlot::default();
    }

    /// `(full walks, partial listings)` done by the scans that used this cache.
    pub fn walk_counts(&self) -> (u64, u64) {
        (self.walks.0, self.walks.1)
    }

    /// Number of files the in-memory state of the last scan remembers (0 when there is none).
    pub fn warm_len(&self) -> usize {
        self.warm.0.as_ref().map_or(0, |w| w.files.len())
    }

    /// Records that the manifest of the last scan was stored under `hash`.
    pub fn note_manifest_hash(&mut self, hash: Hash) {
        if let Some(w) = self.warm.0.as_mut() {
            w.manifest_hash = Some(hash);
        }
    }

    pub(crate) fn remove_entry(&mut self, rel: &str) {
        if self.files.remove(rel).is_some() {
            self.clean = Clean(false);
            self.unsaved.0 += 1;
        }
    }

    pub(crate) fn put_entry(&mut self, rel: String, entry: CacheEntry) {
        if self.files.insert(rel, entry) != Some(entry) {
            self.clean = Clean(false);
            self.unsaved.0 += 1;
        }
    }

    pub(crate) fn replace(&mut self, files: BTreeMap<String, CacheEntry>) {
        if self.files != files {
            self.clean = Clean(false);
            let changed = files
                .iter()
                .filter(|(p, e)| self.files.get(*p) != Some(e))
                .count();
            let gone = self
                .files
                .keys()
                .filter(|p| !files.contains_key(*p))
                .count();
            self.unsaved.0 += changed + gone;
        }
        self.files = files;
    }
}

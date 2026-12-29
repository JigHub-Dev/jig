//! The count and bytes of the loose files of a store (contents and manifest records), kept by every
//! write and removal instead of walked for.
//!
//! A note in the store, `.usage`, hands the figure from one process to the next. A server writes it on
//! its way out, with the build that wrote it, and whoever opens the store reads it and removes it at
//! once, so that a cut never leaves an old one behind. Without a note of this same build, or when a
//! directory of loose files changed after it, the store is counted again on a thread of its own,
//! without holding up whoever writes. Under a ceiling a write waits for that count.

// lang:file

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime};

use jig_fs::WriteOptions;

use crate::manifests;

pub(crate) const NOTE: &str = ".usage";

/// The build a note has to be from: the version and the trunk number `--version` gives.
pub(crate) fn build() -> String {
    format!(
        "{} {}",
        env!("CARGO_PKG_VERSION"),
        option_env!("JIG_BUILD_TX").unwrap_or("-")
    )
}

#[derive(Debug, Default)]
pub(crate) struct Loose {
    /// Count and bytes, once known.
    exact: Option<(u64, u64)>,
    /// While counting: what was put (its length) or removed (`None`) since it began.
    counting: Option<HashMap<PathBuf, Option<u64>>>,
    /// The note has been read and removed, or is not to be.
    looked: bool,
    /// A note was written by this process: the next write or removal takes it away.
    saved: bool,
    /// Bumped to drop a count in progress.
    round: u64,
}

#[derive(Debug)]
pub(crate) struct Tally {
    root: PathBuf,
    state: Mutex<Loose>,
    counted: Condvar,
    /// Read by who puts or removes a loose file, from before it is noted here until it is done;
    /// written by the count, to begin and to end between two of those.
    pub(crate) moving: RwLock<()>,
    /// A test holds it to keep a count from going on.
    #[cfg(test)]
    pub(crate) walking: Mutex<()>,
}

impl Tally {
    pub(crate) fn new(root: &Path) -> Arc<Tally> {
        Arc::new(Tally {
            root: root.to_path_buf(),
            state: Mutex::default(),
            counted: Condvar::new(),
            moving: RwLock::new(()),
            #[cfg(test)]
            walking: Mutex::new(()),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Loose> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets go of the lock until a count ends or is dropped.
    pub(crate) fn wait<'a>(&self, state: MutexGuard<'a, Loose>) -> MutexGuard<'a, Loose> {
        self.counted.wait(state).unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the note and removes it: what an open does, once it holds the store.
    pub(crate) fn take(&self) {
        self.look(&mut self.lock());
    }

    /// Count and bytes; `None` while they are being counted, which begins here if need be.
    pub(crate) fn figure(self: &Arc<Self>, state: &mut Loose) -> Option<(u64, u64)> {
        self.look(state);
        if state.exact.is_none() && state.counting.is_none() {
            self.count(state);
        }
        state.exact
    }

    /// A file of `len` bytes is about to be put at `path`.
    pub(crate) fn add(&self, state: &mut Loose, path: &Path, len: u64) {
        self.look(state);
        self.unsave(state);
        if let Some(since) = state.counting.as_mut() {
            since.insert(path.to_path_buf(), Some(len));
        }
        if let Some((n, bytes)) = state.exact.as_mut() {
            *n += 1;
            *bytes = bytes.saturating_add(len);
        }
    }

    /// The file of `len` bytes at `path` was removed.
    pub(crate) fn remove(&self, path: &Path, len: u64) {
        let mut state = self.lock();
        self.look(&mut state);
        self.unsave(&mut state);
        if let Some(since) = state.counting.as_mut() {
            since.insert(path.to_path_buf(), None);
        }
        if let Some((n, bytes)) = state.exact.as_mut() {
            *n = n.saturating_sub(1);
            *bytes = bytes.saturating_sub(len);
        }
    }

    /// Whether a count is going on.
    #[cfg(test)]
    pub(crate) fn is_counting(&self) -> bool {
        self.lock().counting.is_some()
    }

    /// Files changed without being told here: what was known is dropped.
    pub(crate) fn forget(&self) {
        let mut state = self.lock();
        let round = state.round + 1;
        *state = Loose {
            looked: true,
            round,
            ..Loose::default()
        };
        self.drop_note();
        self.counted.notify_all();
    }

    /// Writes the figure for the next process, on the way out.
    pub(crate) fn save(&self) {
        let mut state = self.lock();
        let Some((n, bytes)) = state.exact else {
            return;
        };
        let path = self.root.join(NOTE);
        let text = format!("{} {n} {bytes}\n", build());
        state.saved = jig_fs::write_atomic(&path, text.as_bytes(), WriteOptions::default()).is_ok();
    }

    fn unsave(&self, state: &mut Loose) {
        if std::mem::take(&mut state.saved) {
            self.drop_note();
        }
    }

    /// Removes the note for good; `false` when there is still one.
    fn drop_note(&self) -> bool {
        match fs::remove_file(self.root.join(NOTE)) {
            Ok(()) => jig_fs::sync_dir(&self.root).is_ok(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        }
    }

    fn look(&self, state: &mut Loose) {
        if std::mem::replace(&mut state.looked, true) {
            return;
        }
        let path = self.root.join(NOTE);
        let text = fs::read_to_string(&path);
        let at = fs::metadata(&path).and_then(|m| m.modified());
        // Gone before anything is written: a note that stayed would outlive a cut.
        if !self.drop_note() {
            return;
        }
        let (Ok(text), Ok(at)) = (text, at) else {
            return;
        };
        let Some(figure) = text.strip_prefix(&format!("{} ", build())) else {
            return;
        };
        let figure: Vec<u64> = figure
            .split_whitespace()
            .filter_map(|f| f.parse().ok())
            .collect();
        // A build that does not know the note writes without removing it.
        if let [n, bytes] = figure[..]
            && self.untouched_since(at)
        {
            state.exact = Some((n, bytes));
        }
    }

    /// Whether no directory of loose files had one put or removed after `at`.
    fn untouched_since(&self, at: SystemTime) -> bool {
        [self.root.clone(), self.root.join(manifests::DIR)]
            .iter()
            .flat_map(|base| fs::read_dir(base).into_iter().flatten().flatten())
            .filter(|shard| shard.file_name().len() == 2)
            .all(|shard| {
                shard
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|changed| changed <= at)
            })
    }

    fn count(self: &Arc<Self>, state: &mut Loose) {
        state.counting = Some(HashMap::new());
        let (tally, round) = (Arc::clone(self), state.round);
        let spawned = std::thread::Builder::new()
            .name("jig-count".into())
            .spawn(move || tally.walk(round));
        if spawned.is_err() {
            // No thread to be had: counted here, with whoever writes waiting.
            let found = self.listed();
            state.counting = None;
            state.exact = Some((found.len() as u64, found.values().sum()));
        }
    }

    fn listed(&self) -> HashMap<PathBuf, u64> {
        let contents = crate::pack::list_loose_in(&self.root, Duration::ZERO, &|| {})
            .into_iter()
            .map(|(_, path, len, _)| (path, len));
        let records = manifests::list_records_in(&self.root, &|| {})
            .into_iter()
            .map(|(_, path, len, _)| (path, len));
        contents.chain(records).collect()
    }

    fn walk(&self, round: u64) {
        #[cfg(test)]
        let _held = self.walking.lock().unwrap_or_else(|e| e.into_inner());
        // Who was noted before the count began has its file in place once this is had.
        drop(self.moving.write().unwrap_or_else(|e| e.into_inner()));
        let found = self.listed();
        let mut n = found.len() as u64;
        let mut bytes: u64 = found.values().sum();
        let _still = self.moving.write().unwrap_or_else(|e| e.into_inner());
        let mut state = self.lock();
        if state.round != round {
            return;
        }
        let Some(since) = state.counting.take() else {
            return;
        };
        // What changed meanwhile counts as it is now, whether the walk saw it or not.
        for (path, len) in since {
            if let Some(seen) = found.get(&path) {
                n -= 1;
                bytes -= seen;
            }
            if let Some(len) = len {
                n += 1;
                bytes += len;
            }
        }
        state.exact = Some((n, bytes));
        self.counted.notify_all();
    }
}

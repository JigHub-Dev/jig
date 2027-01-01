// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::tr;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::time::Duration;

use crate::pack::{Cache, PackSet};
use crate::tally::{Loose, Tally};

/// How many queues the blobs waiting for a flush are spread over (by the first byte of the hash),
/// so concurrent publishers rarely wait for each other's `rename`.
const STRIPES: usize = 16;

/// How many blobs were published and how many of them a [`BlobStore::sync`] made durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobCounters {
    /// Blobs that became visible under their final name.
    pub published: u64,
    /// Blobs that a sync flushed. After a final sync this equals `published`.
    pub flushed: u64,
}

use jig_fs::FileKind;
use jig_types::{ErrorCode, Hash, JigError};

type Result<T> = std::result::Result<T, JigError>;

/// Immutable content-addressed storage: `blobs/ab/<rest of the hex hash>`, mode 0444.
///
/// Writes are not durable on their own: new blobs are remembered and flushed by [`BlobStore::sync`],
/// which the caller runs before it appends (or saves) a record that refers to them. When `sync`
/// returns, every blob that was published before the call is durable, whoever published it.
#[derive(Debug)]
pub struct BlobStore {
    pub(crate) root: PathBuf,
    tmp: PathBuf,
    /// The packs (see `pack.rs`); blobs not found loose are looked up here.
    pub(crate) packs: RwLock<Arc<PackSet>>,
    /// Reconstructed contents of packed blobs read recently (bases of delta chains).
    pub(crate) cache: &'static Mutex<Cache>,
    pending: Vec<Mutex<Vec<PathBuf>>>,
    sync_state: Mutex<SyncState>,
    synced: Condvar,
    pub(crate) counter: AtomicU64,
    /// The copies handed out by `readable_path`.
    pub(crate) copies: Arc<Mutex<crate::pack::Copies>>,
    /// Count and bytes of the loose blobs, kept by writes and removals (see `tally.rs`).
    pub(crate) tally: Arc<Tally>,
    /// The write barrier of a collection: the contents somebody stored or found present while it ran.
    barrier_on: AtomicBool,
    barrier: Mutex<HashSet<Hash>>,
    /// The manifest records put in place since the barrier began, in that order.
    barrier_records: Mutex<Vec<Hash>>,
    /// Held to read from the rename of a loose file until the barrier has it, and to write by who
    /// starts the barrier or asks it: no file is there to be found and missing from the barrier.
    placing: RwLock<()>,
    /// By device: whether a file there can share its blocks with one of the store.
    reflinks: Mutex<HashMap<u64, bool>>,
    /// The most bytes the store may take (`u64::MAX`: no limit).
    ceiling: AtomicU64,
    /// Room held by [`Reservation`]s.
    reserved: AtomicU64,
    /// What every entry of a trunk's tip takes of the ceiling (0: nothing).
    entry_min: AtomicU64,
    /// The most entries the open trunks may count together (`u64::MAX`: no limit).
    entry_max: AtomicU64,
    /// What each trunk that shares these blobs counts: every entry of the tip for `principal`, the
    /// paths its origin did not have for the others.
    entries: Mutex<BTreeMap<String, u64>>,
    /// Closed trunks: they count for nothing.
    closed_trunks: Mutex<BTreeSet<String>>,
    published: AtomicU64,
    flushed: AtomicU64,
}

thread_local! {
    static TRIAL: std::cell::RefCell<Option<Trial>> = const { std::cell::RefCell::new(None) };
}

/// Notes what an operation publishes, so that it can be taken back if it is refused. It follows the
/// thread that runs it; whoever hands work to other threads enters it there too ([`Trial::current`]).
#[derive(Debug, Clone, Default)]
pub struct Trial(Arc<TrialState>);

#[derive(Debug, Default)]
struct TrialState {
    /// The ceiling does not refuse: for looking at a folder of a full project (taken back after).
    lifted: bool,
    stored: Mutex<Vec<Hash>>,
}

impl Trial {
    pub fn new(lifted: bool) -> Trial {
        Trial(Arc::new(TrialState {
            lifted,
            stored: Mutex::default(),
        }))
    }

    /// The one this thread runs under.
    pub fn current() -> Option<Trial> {
        TRIAL.with_borrow(Clone::clone)
    }

    /// Runs `f` under this trial; what it publishes is also noted by the one around it.
    pub fn run<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<Trial>);
        impl Drop for Restore {
            fn drop(&mut self) {
                TRIAL.set(self.0.take());
            }
        }
        let outer = Restore(TRIAL.replace(Some(self.clone())));
        let out = f();
        if let Some(around) = outer.0.as_ref().filter(|a| !Arc::ptr_eq(&a.0, &self.0)) {
            locked(&around.0.stored).extend(locked(&self.0.stored).iter().copied());
        }
        out
    }

    /// The contents published under it that the store did not hold.
    pub fn stored(&self) -> Vec<Hash> {
        locked(&self.0.stored).clone()
    }
}

/// What a store takes on disk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlobUsage {
    pub loose_count: u64,
    pub loose_bytes: u64,
    pub packs: u64,
    pub pack_bytes: u64,
}

/// Room held for content on its way in (an upload being staged): it counts against the ceiling until
/// it is dropped.
#[derive(Debug)]
pub struct Reservation<'a> {
    store: &'a BlobStore,
    bytes: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.store.reserved.fetch_sub(self.bytes, Ordering::SeqCst);
    }
}

/// The flushes in progress: each `sync` takes a batch number and the blobs queued so far.
#[derive(Debug, Default)]
struct SyncState {
    next_batch: u64,
    inflight: BTreeSet<u64>,
    /// How many batches have failed since the store was opened.
    failures: u64,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
thread_local! {
    /// Called once, by the next file this thread puts in place, before the barrier has it.
    pub(crate) static PLACED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl BlobStore {
    /// Opens (creating if needed) the store at `root`. Leftover temporary files are not touched: call
    /// [`BlobStore::reset_tmp`] once the project's log lock is held, so a second process that merely
    /// tried to open the project cannot delete the temporaries of the one that owns it.
    pub fn open(root: &Path) -> Result<BlobStore> {
        let tmp = root.join(".tmp");
        fs::create_dir_all(root)?;
        fs::create_dir_all(&tmp)?;
        let packs = PackSet::load(&root.join("packs"), None);
        Ok(BlobStore {
            root: root.to_path_buf(),
            tmp,
            packs: RwLock::new(Arc::new(packs)),
            cache: &crate::pack::SHARED_CACHE,
            pending: (0..STRIPES).map(|_| Mutex::new(Vec::new())).collect(),
            sync_state: Mutex::new(SyncState::default()),
            synced: Condvar::new(),
            counter: AtomicU64::new(0),
            copies: Arc::default(),
            tally: Tally::new(root),
            barrier_on: AtomicBool::new(false),
            barrier: Mutex::new(HashSet::new()),
            barrier_records: Mutex::new(Vec::new()),
            placing: RwLock::new(()),
            reflinks: Mutex::default(),
            ceiling: AtomicU64::new(u64::MAX),
            reserved: AtomicU64::new(0),
            entry_min: AtomicU64::new(0),
            entry_max: AtomicU64::new(u64::MAX),
            entries: Mutex::default(),
            closed_trunks: Mutex::default(),
            published: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
        })
    }

    /// What the store takes on disk. The loose figures are kept by every write and removal; while
    /// they are being counted again it waits, without holding up whoever writes.
    pub fn usage(&self) -> BlobUsage {
        let (loose_count, loose_bytes) = {
            let mut state = self.tally.lock();
            loop {
                if let Some(figure) = self.tally.figure(&mut state) {
                    break figure;
                }
                state = self.tally.wait(state);
            }
        };
        let packs = self.packs_snapshot();
        BlobUsage {
            loose_count,
            loose_bytes,
            packs: packs.packs.len() as u64,
            pack_bytes: packs.pack_bytes(),
        }
    }

    /// Notes the loose figures for the next process: what a server does on its way out.
    pub fn save_usage(&self) {
        self.tally.save();
    }

    /// The most bytes the store may take: from now on new content that would pass it is refused with
    /// `QuotaExceeded` before it is stored. Manifests are not refused, so deletions always fit.
    pub fn set_ceiling(&self, ceiling: Option<u64>) {
        self.ceiling
            .store(ceiling.unwrap_or(u64::MAX), Ordering::SeqCst);
    }

    /// The ceiling in bytes (`u64::MAX`: none).
    pub fn ceiling(&self) -> u64 {
        self.ceiling.load(Ordering::SeqCst)
    }

    /// What an entry costs under the ceiling and the most entries the project may hold (0: no
    /// limit, for either).
    pub fn set_entry_rules(&self, min_bytes: u64, max_entries: u64) {
        self.entry_min.store(min_bytes, Ordering::SeqCst);
        let max = if max_entries == 0 {
            u64::MAX
        } else {
            max_entries
        };
        self.entry_max.store(max, Ordering::SeqCst);
    }

    /// The entries counted against `[quota]`, over all the open trunks.
    pub fn entries(&self) -> u64 {
        let closed = locked(&self.closed_trunks);
        locked(&self.entries)
            .iter()
            .filter(|(trunk, _)| !closed.contains(*trunk))
            .map(|(_, count)| count)
            .sum()
    }

    pub(crate) fn set_trunk_closed(&self, trunk: &str, closed: bool) {
        let mut set = locked(&self.closed_trunks);
        if closed {
            set.insert(trunk.to_string());
        } else {
            set.remove(trunk);
        }
    }

    /// What those entries take of the ceiling.
    pub fn entry_charge(&self) -> u64 {
        self.entries()
            .saturating_mul(self.entry_min.load(Ordering::SeqCst))
    }

    pub(crate) fn trunk_entries(&self, trunk: &str) -> u64 {
        locked(&self.entries).get(trunk).copied().unwrap_or(0)
    }

    pub(crate) fn set_trunk_entries(&self, trunk: &str, count: u64) {
        locked(&self.entries).insert(trunk.to_string(), count);
    }

    /// `QuotaExceeded` when the project cannot hold `added` entries more. Adding none always passes,
    /// so a project already over a limit can still delete.
    pub fn check_growth(&self, added: u64) -> Result<()> {
        if added == 0 {
            return Ok(());
        }
        let (held, max) = (self.entries(), self.entry_max.load(Ordering::SeqCst));
        if held.saturating_add(added) > max {
            let brings = if held == 0 {
                tr!(es: "el repositorio trae {added} archivos", en: "the repository brings {added} files")
            } else {
                tr!(es: "el proyecto tiene {held} archivos y este cambio suma {added}", en: "the project has {held} files and this change adds {added}")
            };
            return Err(JigError::new(
                ErrorCode::QuotaExceeded,
                tr!(es: "{brings}: el tope de este servidor es {max} archivos por proyecto", en: "{brings}: the limit of this server is {max} files per project"),
            )
            .with_details(serde_json::json!({
                "reason": "files_per_project", "files": held, "added": added, "max": max,
            })));
        }
        let cost = added.saturating_mul(self.entry_min.load(Ordering::SeqCst));
        self.with_room(cost).map(drop)
    }

    /// Holds room for `bytes` that are kept outside the store for now (a staging area of uploads), so
    /// that nothing else takes it: checked and counted in one step, `QuotaExceeded` if it does not fit.
    pub fn reserve(&self, bytes: u64) -> Result<Reservation<'_>> {
        let (_moving, _state) = self.with_room(bytes)?;
        self.reserved.fetch_add(bytes, Ordering::SeqCst);
        Ok(Reservation { store: self, bytes })
    }

    /// The locks to note a write with, once `bytes` more fit under the ceiling. Under a ceiling it
    /// waits for a count in progress.
    fn with_room(&self, bytes: u64) -> Result<(RwLockReadGuard<'_, ()>, MutexGuard<'_, Loose>)> {
        loop {
            let moving = self.tally.moving.read().unwrap_or_else(|e| e.into_inner());
            let mut state = self.tally.lock();
            if let Some(fits) = self.room(&mut state, bytes) {
                return fits.map(|()| (moving, state));
            }
            // Never held while waiting: the count needs it.
            drop(moving);
            drop(self.tally.wait(state));
        }
    }

    /// Whether `bytes` more fit under the ceiling; `None` while only the count can tell.
    fn room(&self, state: &mut Loose, bytes: u64) -> Option<Result<()>> {
        let ceiling = self.ceiling.load(Ordering::SeqCst);
        if ceiling == u64::MAX || bytes == 0 {
            return Some(Ok(()));
        }
        let (_, loose) = self.tally.figure(state)?;
        let used = loose
            .saturating_add(self.packs_snapshot().pack_bytes())
            .saturating_add(self.reserved.load(Ordering::SeqCst))
            .saturating_add(self.entry_charge());
        if used.saturating_add(bytes) <= ceiling {
            return Some(Ok(()));
        }
        let left = ceiling.saturating_sub(used);
        Some(Err(JigError::new(
            ErrorCode::QuotaExceeded,
            tr!(es: "no cabe: quedan {left} bytes del espacio del proyecto y este contenido pesa {bytes}; no se guardó y tu trabajo sigue en la carpeta. Quita o ignora lo que no sea código, o pide más espacio", en: "it does not fit: {left} bytes of the project's space are left and this content takes {bytes}; it was not saved and your work is still in the folder. Remove or ignore what is not code, or ask for more space"
            ),
        )
        .with_details(
            serde_json::json!({"used_bytes": used, "quota_bytes": ceiling, "incoming_bytes": bytes}),
        )))
    }

    /// Whether the store already holds the content of the file at `path`; stores nothing.
    pub fn holds_file(&self, path: &Path) -> Result<bool> {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(fs::File::open(path)?)?;
        let size = fs::metadata(path)?.len();
        Ok(self.has_content(&Hash(*hasher.finalize().as_bytes()), size))
    }

    /// Removes the loose file (content or manifest record) at `path` and takes it off the count.
    pub fn unlink_loose(&self, path: &Path) -> std::io::Result<()> {
        let _moving = self.tally.moving.read().unwrap_or_else(|e| e.into_inner());
        let len = fs::symlink_metadata(path)?.len();
        fs::remove_file(path)?;
        self.tally.remove(path, len);
        Ok(())
    }

    /// Call after loose files changed without going through the store: they are counted again.
    pub fn forget_usage(&self) {
        self.tally.forget();
    }

    /// Starts recording every content that is stored or found present. A collector that marks while
    /// writers run must not delete what it records.
    pub fn start_barrier(&self) {
        let _placed = self.placing.write().unwrap_or_else(|e| e.into_inner());
        locked(&self.barrier).clear();
        locked(&self.barrier_records).clear();
        self.barrier_on.store(true, Ordering::SeqCst);
    }

    /// The manifest records put in place since [`BlobStore::start_barrier`], past the first `known`.
    /// With a [`BlobStore::list_records`] made after the barrier began they are every record there
    /// is, without reading a clock: a rename comes before the barrier, and the list has it, or after,
    /// and it is here as soon as anybody can find it.
    pub fn records_placed(&self, known: usize) -> Vec<Hash> {
        let _placed = self.placing.write().unwrap_or_else(|e| e.into_inner());
        let records = locked(&self.barrier_records);
        records.get(known..).unwrap_or_default().to_vec()
    }

    /// Ends the recording of [`BlobStore::start_barrier`].
    pub fn stop_barrier(&self) {
        self.barrier_on.store(false, Ordering::SeqCst);
        *locked(&self.barrier) = HashSet::new();
        *locked(&self.barrier_records) = Vec::new();
    }

    /// Whether `hash` was stored or found present since [`BlobStore::start_barrier`].
    pub fn barrier_holds(&self, hash: &Hash) -> bool {
        locked(&self.barrier).contains(hash)
    }

    pub(crate) fn touched(&self, hash: &Hash) {
        if self.barrier_on.load(Ordering::SeqCst) {
            locked(&self.barrier).insert(*hash);
        }
    }

    /// Removes the temporary files a crashed process left behind.
    pub fn reset_tmp(&self) -> Result<()> {
        match fs::remove_dir_all(&self.tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        fs::create_dir_all(&self.tmp)?;
        self.clean_packs();
        self.tally.take();
        Ok(())
    }

    /// How many blobs were published and flushed since the store was opened.
    pub fn counters(&self) -> BlobCounters {
        BlobCounters {
            published: self.published.load(Ordering::SeqCst),
            flushed: self.flushed.load(Ordering::SeqCst),
        }
    }

    /// How many published blobs are waiting for the next [`BlobStore::sync`].
    pub fn pending_count(&self) -> usize {
        self.pending.iter().map(|q| locked(q).len()).sum()
    }

    /// The path where the blob with this hash lives (it may not exist).
    pub fn get_path(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    /// Whether the blob exists.
    pub fn contains(&self, hash: &Hash) -> bool {
        let found = fs::symlink_metadata(self.get_path(hash)).is_ok() || self.packed_contains(hash);
        if found {
            self.touched(hash);
        }
        found
    }

    /// Whether the blob exists and has `size` bytes. A blob of the wrong length (a torn write) is
    /// not content that may be shared: storing the same content again replaces it.
    pub fn has_content(&self, hash: &Hash, size: u64) -> bool {
        let loose =
            fs::symlink_metadata(self.get_path(hash)).is_ok_and(|m| m.is_file() && m.len() == size);
        let found = loose || self.packed_size(hash) == Some(size);
        if found {
            self.touched(hash);
        }
        found
    }

    /// The content length of the blob, loose or packed; `None` if absent.
    pub fn size_of(&self, hash: &Hash) -> Option<u64> {
        match fs::symlink_metadata(self.get_path(hash)) {
            Ok(m) if m.is_file() => Some(m.len()),
            Ok(_) => None,
            Err(_) => self.packed_size(hash),
        }
    }

    /// Reads the whole blob (loose, or rebuilt from its pack), checked against its hash: `NotFound`
    /// if absent, `Corrupt` if the content is not the one stored.
    pub fn read(&self, hash: &Hash) -> Result<Vec<u8>> {
        match fs::read(self.get_path(hash)) {
            Ok(bytes) if Hash::of(&bytes) == *hash => Ok(bytes),
            // The loose file of a packed blob is only a cache.
            Ok(_) => self.read_packed(hash)?.ok_or_else(|| damaged(hash)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self
                .read_packed(hash)?
                .ok_or_else(|| JigError::not_found(format!("blob {hash} does not exist"))),
            Err(e) => Err(e.into()),
        }
    }

    /// Stores the regular file at `src` and returns its hash.
    ///
    /// The file is cloned (copied if cloning is impossible) into a private temporary first, and the
    /// hash is computed from that snapshot, so a source that changes meanwhile cannot corrupt the store.
    pub fn put_file(&self, src: &Path) -> Result<Hash> {
        self.put_file_flagged(src).map(|(hash, _)| hash)
    }

    /// Like [`BlobStore::put_file`], also reporting whether the blob was new to the store.
    pub fn put_file_flagged(&self, src: &Path) -> Result<(Hash, bool)> {
        let st = jig_fs::lstat(src)?;
        if st.kind != FileKind::File {
            return Err(
                JigError::invalid(format!("{} is not a regular file", src.display()))
                    .server_path(src),
            );
        }
        let tmp = self.tmp_path();
        jig_fs::clone_or_copy_file(src, &tmp)?;
        let finish = || -> Result<(Hash, bool)> {
            if jig_fs::lstat(&tmp)?.kind != FileKind::File {
                return Err(
                    JigError::invalid(format!("{} is not a regular file", src.display()))
                        .server_path(src),
                );
            }
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(fs::File::open(&tmp)?)?;
            let hash = Hash(*hasher.finalize().as_bytes());
            if self.intact(&hash, jig_fs::lstat(&tmp)?.size) {
                return Ok((hash, false));
            }
            jig_fs::os::set_mode(&tmp, 0o444)?;
            self.publish(&tmp, &hash, true)?;
            Ok((hash, true))
        };
        let result = finish();
        let _ = fs::remove_file(&tmp);
        result
    }

    /// Stores `bytes` and returns their hash.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<Hash> {
        self.put(bytes, true)
    }

    /// Like [`BlobStore::put_bytes`] for the project's own bookkeeping (manifests), which the
    /// ceiling never refuses.
    pub(crate) fn put_metadata(&self, bytes: &[u8]) -> Result<Hash> {
        self.put(bytes, false)
    }

    fn put(&self, bytes: &[u8], charged: bool) -> Result<Hash> {
        let hash = Hash::of(bytes);
        if self.intact(&hash, bytes.len() as u64) {
            return Ok(hash);
        }
        let tmp = self.tmp_path();
        let finish = || -> Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&tmp)?;
            f.write_all(bytes)?;
            drop(f);
            self.publish(&tmp, &hash, charged)
        };
        let result = finish();
        let _ = fs::remove_file(&tmp);
        result.map(|()| hash)
    }

    /// Makes every blob published before the call durable, whoever published it.
    ///
    /// Callers do not queue behind one another: each takes the blobs queued so far as a numbered
    /// batch and submits them in parallel with the others (the drive flush itself is shared, see
    /// `jig_fs::full_fsync`); it then waits only for the earlier batches still in flight, which may
    /// hold blobs it depends on. A call that finds nothing unflushed returns at once.
    pub fn sync(&self) -> Result<()> {
        // Everything published so far is already flushed (the count of published blobs is raised
        // before a rename and the flushed one after the flush, so an unfinished flush never passes).
        if self.flushed.load(Ordering::SeqCst) >= self.published.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (id, paths, failures_before) = {
            let mut queues: Vec<_> = self.pending.iter().map(locked).collect();
            let mut state = locked(&self.sync_state);
            let id = state.next_batch;
            state.next_batch += 1;
            state.inflight.insert(id);
            let paths: Vec<PathBuf> = queues
                .iter_mut()
                .flat_map(|queue| std::mem::take(&mut **queue))
                .collect();
            (id, paths, state.failures)
        };
        let result = self.sync_paths(&paths);
        if result.is_err() {
            // A blob that no longer exists is reported once and not retried forever.
            let mut gone = 0;
            for path in &paths {
                if fs::symlink_metadata(path).is_ok() {
                    locked(&self.pending[stripe_of(path)]).push(path.clone());
                } else {
                    gone += 1;
                }
            }
            self.flushed.fetch_add(gone, Ordering::SeqCst);
        }
        let mut state = locked(&self.sync_state);
        state.inflight.remove(&id);
        if result.is_ok() {
            self.flushed.fetch_add(paths.len() as u64, Ordering::SeqCst);
        } else {
            state.failures += 1;
        }
        self.synced.notify_all();
        while state.inflight.range(..id).next().is_some() {
            state = self.synced.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        result?;
        if state.failures != failures_before {
            return Err(JigError::new(
                ErrorCode::Io,
                "another flush of blobs failed while this one waited for it",
            ));
        }
        Ok(())
    }

    /// Makes `paths` durable with one drive flush: every file and directory is submitted with a
    /// plain `fsync`, then a single `F_FULLFSYNC` empties the drive cache for all of them.
    fn sync_paths(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut dirs: Vec<&Path> = Vec::new();
        let mut missing: Vec<&Path> = Vec::new();
        for p in paths {
            match fs::File::open(p) {
                Ok(f) => jig_fs::fsync_submit(&f)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // A pack published meanwhile takes the loose copy away, and is durable.
                    if !hash_at(p).is_some_and(|h| self.packed_contains(&h)) {
                        missing.push(p);
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
            if let Some(d) = p.parent()
                && !dirs.contains(&d)
            {
                dirs.push(d);
            }
        }
        // A shard of records is one level deeper: its own entry is flushed too.
        let records = self.root.join(crate::manifests::DIR);
        if dirs.iter().any(|d| d.parent() == Some(records.as_path())) {
            dirs.push(&records);
        }
        for d in dirs {
            jig_fs::fsync_submit(&fs::File::open(d)?)?;
        }
        jig_fs::full_fsync_path(&self.root)?;
        if let Some(first) = missing.first() {
            return Err(JigError::not_found(format!(
                "{} blob(s) disappeared before they were flushed, for example {}",
                missing.len(),
                first.display()
            ))
            .server_path(first));
        }
        Ok(())
    }

    /// Moves a finished temporary file to its final name and queues it for the next [`BlobStore::sync`].
    fn publish(&self, tmp: &Path, hash: &Hash, charged: bool) -> Result<()> {
        self.publish_at(tmp, &self.get_path(hash), hash, charged)
    }

    /// [`BlobStore::publish`] to `dest`, where the blob of `hash` is kept.
    pub(crate) fn publish_at(
        &self,
        tmp: &Path,
        dest: &Path,
        hash: &Hash,
        charged: bool,
    ) -> Result<()> {
        // Before the rename: a power cut must not leave a content of zeros under its hash, which a
        // later `put` would take for stored (it looks at the length).
        jig_fs::fsync_submit(&fs::File::open(tmp)?)?;
        // The room is checked and taken in one step, so that writers at once cannot pass the ceiling.
        let size = fs::symlink_metadata(tmp)?.len();
        let trial = Trial::current();
        let charged = charged && !trial.as_ref().is_some_and(|t| t.0.lifted);
        let dest = dest.to_path_buf();
        let moving = {
            let (moving, mut state) = if charged {
                self.with_room(size)?
            } else {
                (
                    self.tally.moving.read().unwrap_or_else(|e| e.into_inner()),
                    self.tally.lock(),
                )
            };
            self.tally.add(&mut state, &dest, size);
            moving
        };
        if let Some(dir) = dest.parent() {
            fs::create_dir_all(dir)?;
        }
        // The queue lock is held across the rename and the push, so a concurrent `sync` (which takes
        // every queue) either runs before the rename (the blob is not visible yet and is queued for
        // the next one) or after the push (it flushes the blob). A visible blob that is not queued
        // cannot exist. `published` is raised first, so no `sync` can take the quick way out while the
        // blob is visible and not yet flushed.
        let mut queue = locked(&self.pending[stripe_of(&dest)]);
        let placing = self.placing.read().unwrap_or_else(|e| e.into_inner());
        self.published.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = jig_fs::rename(tmp, &dest) {
            self.published.fetch_sub(1, Ordering::SeqCst);
            self.forget_usage();
            return Err(e.into());
        }
        drop(moving);
        #[cfg(test)]
        if let Some(placed) = PLACED.with(|p| p.borrow_mut().take()) {
            placed();
        }
        self.touched(hash);
        if self.barrier_on.load(Ordering::SeqCst)
            && dest.starts_with(self.root.join(crate::manifests::DIR))
        {
            locked(&self.barrier_records).push(*hash);
        }
        drop(placing);
        queue.push(dest);
        if let Some(trial) = trial {
            locked(&trial.0.stored).push(*hash);
        }
        Ok(())
    }

    pub(crate) fn tmp_path(&self) -> PathBuf {
        self.tmp.join(format!(
            "{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// [`BlobStore::read`], for whoever wants the check to show at the call.
    pub fn read_verified(&self, hash: &Hash) -> Result<Vec<u8>> {
        self.read(hash)
    }

    /// Fails with `Corrupt` if the loose file of the blob is not its content; passes if there is none.
    pub(crate) fn check_loose(&self, hash: &Hash) -> Result<()> {
        let file = match fs::File::open(self.get_path(hash)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(file)?;
        if Hash(*hasher.finalize().as_bytes()) != *hash {
            return Err(damaged(hash));
        }
        Ok(())
    }

    /// Whether there is a loose file to read the blob from. A damaged one that a pack also holds is
    /// removed: the pack is the copy that counts.
    pub(crate) fn sound_loose(&self, hash: &Hash) -> Result<bool> {
        let path = self.get_path(hash);
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        match self.check_loose(hash) {
            Ok(()) => Ok(true),
            Err(e) if e.code == ErrorCode::Corrupt && self.packed_contains(hash) => {
                self.unlink_loose(&path)?;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether a file of this store can share its blocks with one in `dir` (asked once per
    /// filesystem).
    pub fn reflinks_into(&self, dir: &Path) -> bool {
        let Ok(dev) = fs::metadata(dir).map(|m| jig_fs::os::MetadataExt::dev(&m)) else {
            return false;
        };
        if let Some(&known) = locked(&self.reflinks).get(&dev) {
            return known;
        }
        let src = self.tmp_path();
        let dst = dir.join(format!(
            ".probe.jig-tmp.{}.{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        ));
        let shares = fs::write(&src, b"probe")
            .and_then(|()| jig_fs::clone_file(&src, &dst))
            .is_ok();
        let _ = fs::remove_file(&src);
        let _ = fs::remove_file(&dst);
        locked(&self.reflinks).insert(dev, shares);
        shares
    }

    /// Writes the loose copy of a packed blob. It is a cache: it is not charged to the quota's room
    /// nor queued for [`BlobStore::sync`], as the pack already holds the content durably.
    pub(crate) fn cache_loose(&self, hash: &Hash, bytes: &[u8], mtime_ns: i64) -> Result<()> {
        let tmp = self.tmp_path();
        let dest = self.get_path(hash);
        let written = (|| -> Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&tmp)?;
            f.write_all(bytes)?;
            jig_fs::fsync_submit(&f)?;
            let at = std::time::UNIX_EPOCH
                + Duration::from_nanos(u64::try_from(mtime_ns).unwrap_or_default());
            f.set_modified(at)?;
            drop(f);
            if let Some(dir) = dest.parent() {
                fs::create_dir_all(dir)?;
            }
            let _moving = self.tally.moving.read().unwrap_or_else(|e| e.into_inner());
            // Counted in, not forgotten: forgetting makes the store be counted again.
            self.tally
                .add(&mut self.tally.lock(), &dest, bytes.len() as u64);
            if let Err(e) = jig_fs::rename(&tmp, &dest) {
                self.forget_usage();
                return Err(e.into());
            }
            Ok(())
        })();
        let _ = fs::remove_file(&tmp);
        written?;
        self.touched(hash);
        Ok(())
    }

    /// Whether the content is stored and whole, so that storing it again has nothing to do: a power
    /// cut can leave a file of the right length full of zeros.
    fn intact(&self, hash: &Hash, size: u64) -> bool {
        self.has_content(hash, size) && self.check_loose(hash).is_ok()
    }
}

fn damaged(hash: &Hash) -> JigError {
    JigError::corrupt(format!("blob {hash} does not match its hash"))
}

/// The hash a loose file is named after.
pub(crate) fn hash_at(path: &Path) -> Option<Hash> {
    let first = path.parent()?.file_name()?.to_str()?;
    let rest = path.file_name()?.to_str()?;
    Hash::from_hex(&format!("{first}{rest}")).ok()
}

/// The queue a blob belongs to: its parent directory is named after the first byte of its hash.
fn stripe_of(blob: &Path) -> usize {
    blob.parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .and_then(|name| usize::from_str_radix(name, 16).ok())
        .map_or(0, |byte| byte % STRIPES)
}

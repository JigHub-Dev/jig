// lang:file

use jig_fs::os::OsStrExt;
use jig_types::tr;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use jig_fs::{FileKind, Stat, lstat};
use jig_store::Store;
use jig_types::{
    Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath, Result, spelling_collision,
};

use crate::cache::{CacheEntry, StatCache, WarmSlot};
use crate::generated::Generated;
use crate::rules::{
    RULE_FILES, RuleSet, is_apply_temp_name, is_blocked_path, is_builtin_ignored_name,
};
use crate::warm::{
    Checked, DirRec, DirSig, FileSig, ListSigs, Only, Verdict, WFile, Warm, epoch, generated_sig,
    is_racy, join, now_ns, par_collect, par_collect_min, parent_of,
};

/// How many times a file that keeps changing while it is read is retried before giving up with `Busy`.
const READ_ATTEMPTS: usize = 3;

/// Counters of one scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Regular files in the manifest.
    pub files: usize,
    /// Symbolic links in the manifest.
    pub symlinks: usize,
    /// Files whose content was read and stored because their `(mtime_ns, size)` was not in the cache.
    pub reread: usize,
    /// Files whose hash came from the cache without reading them.
    pub cached: usize,
    /// Sockets, FIFOs and devices that were skipped.
    pub skipped_special: usize,
    /// Bytes read from files that were re-read.
    pub bytes_read: u64,
}

/// Result of [`scan`] (and, with a shared manifest, of [`StatCache::scan_shared`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanOutcome<M = Manifest> {
    /// The full state of the folder.
    pub manifest: M,
    /// Contents that were new to the store when this scan stored them (re-read files and symlink
    /// targets), without duplicates.
    pub new_blobs: Vec<Hash>,
    /// Counters.
    pub stats: ScanStats,
    /// Set when nothing changed since a scan whose manifest the caller stored under this hash
    /// (see [`StatCache::note_manifest_hash`]): the manifest need not be stored again.
    pub manifest_hash: Option<Hash>,
}

/// With fewer files to read than this the work stays on the calling thread: threads would cost more than
/// they save.
const PAR_READ_MIN: usize = 32;

/// How many files the full walk finds before they are looked at, together.
const LOOK_BATCH: usize = 4096;

/// What looking at one path the walker found gave, before anything is done with it.
struct Looked {
    st: std::io::Result<Stat>,
    /// The content the stat cache names for it, when the store holds it.
    cached: Option<Hash>,
}

/// The `lstat` of `path` and what the cache knows of it: only reads, so many can run at once.
fn look_at(
    folder: &Path,
    store: &Store,
    cache: &StatCache,
    prev: Option<&HashMap<&str, &WFile>>,
    path: &Path,
) -> Looked {
    let st = lstat(path);
    let cached = st
        .as_ref()
        .ok()
        .filter(|st| st.kind == FileKind::File)
        .and_then(|st| {
            let rel = RelPath::from_path(path.strip_prefix(folder).ok()?).ok()?;
            let remembered = prev
                .and_then(|p| p.get(rel.as_str()))
                .is_some_and(|f| f.sig == FileSig::of(st) && !f.racy && !f.symlink);
            if remembered {
                return None;
            }
            cache
                .lookup(rel.as_str(), st)
                .filter(|h| store.has_content(h, st.size))
        });
    Looked { st, cached }
}

/// A file whose content must be read and stored, queued by `visit_file` and done by `Acc::flush`.
struct Job {
    /// Its slot in `Acc::wfiles` (a placeholder until the job is done).
    slot: usize,
    path: PathBuf,
    st: Stat,
}

/// What reading one file gave: hash, stat after reading, whether the blob was new, and the clock
/// right after the read (for the racy rule, as when files were read one by one).
type Read = Result<(Hash, Stat, bool, i64)>;

fn read_one(store: &Store, path: &Path, st: Stat, hash_only: bool) -> Read {
    let (hash, stable, is_new) = read_stable(store, path, st, hash_only)?;
    Ok((hash, stable, is_new, now_ns()))
}

/// More changed directories than this are cheaper to find with a full walk.
const MAX_RELISTED_DIRS: usize = 256;

/// Takes a photo of `folder`: its manifest, with new contents stored in `store`.
///
/// Symbolic links are never followed (the link target is the entry). Files whose `(mtime_ns, size)`
/// match `cache` are not read again. The cache is updated in memory only when the scan succeeds;
/// persist it with [`StatCache::save`]. Extended attributes are ignored. A file blocked by security
/// rules (`.env`, `*.pem`, ...) that the ignore rules do not ignore fails the scan with `BlockedPath`.
///
/// When `cache` remembers the previous scan of the same folder (see `warm`), only what could have
/// changed is looked at again: the content of files whose signature changed and, with `readdir`,
/// the directories whose signature changed. The full walk is the fallback.
pub fn scan(folder: &Path, store: &Store, cache: &mut StatCache) -> Result<ScanOutcome> {
    let out = scan_arc(folder, store, cache, None)?;
    Ok(ScanOutcome {
        manifest: Arc::unwrap_or_clone(out.manifest),
        new_blobs: out.new_blobs,
        stats: out.stats,
        manifest_hash: out.manifest_hash,
    })
}

impl StatCache {
    /// [`scan`], handing out the manifest this cache remembers instead of a copy of it.
    pub fn scan_shared(
        &mut self,
        folder: &Path,
        store: &Store,
    ) -> Result<ScanOutcome<Arc<Manifest>>> {
        scan_arc(folder, store, self, None)
    }

    /// [`StatCache::scan_shared`] looking only at `paths` (files or directories, there or not; a
    /// directory with all it holds), the directories above them, what was too recent to trust and
    /// the rule files: the rest is taken as the last scan saw it. So it is only for an automatic
    /// photo: `status`, `diff`, `land` and `sync` need the whole folder. Without a remembered
    /// scan, or when a rule changed, it looks at everything.
    pub fn scan_only(
        &mut self,
        folder: &Path,
        store: &Store,
        paths: &[RelPath],
    ) -> Result<ScanOutcome<Arc<Manifest>>> {
        scan_arc(folder, store, self, Some(&Only::new(paths)))
    }

    /// [`add_versioned`] on a shared manifest, which is copied only if something is added.
    pub fn add_versioned_shared(
        &self,
        folder: &Path,
        store: &Store,
        base: &Manifest,
        photo: &mut Arc<Manifest>,
    ) -> Result<bool> {
        let files = versioned_files(folder, store, self, base, photo)?;
        let added = !files.is_empty();
        if added {
            let photo = Arc::make_mut(photo);
            for file in files {
                photo.insert(file.rel, file.entry);
            }
        }
        Ok(added)
    }
}

fn scan_arc(
    folder: &Path,
    store: &Store,
    cache: &mut StatCache,
    only: Option<&Only<'_>>,
) -> Result<ScanOutcome<Arc<Manifest>>> {
    let walk_start = now_ns();
    let root = lstat(folder)?;
    if root.kind != FileKind::Dir {
        return Err(
            JigError::invalid(format!("{} is not a directory", folder.display()))
                .server_path(folder),
        );
    }

    let old = match scan_warm(folder, store, cache, only)? {
        Warmth::Done(out) => return Ok(out),
        Warmth::Full(old) => old,
    };
    cache.walks.0 += 1;
    // What the old state says about each file is still true if the store did not lose contents: it
    // spares the `lstat` of the blob of every unchanged file.
    let prev: Option<HashMap<&str, &WFile>> = old
        .as_ref()
        .filter(|w| w.applies_to(folder, store.dir()))
        .map(|w| w.files.iter().map(|f| (f.rel.as_str(), f)).collect());

    let generated_before = generated_sig(folder);
    let (walker, rules) = build_walker(folder, Generated::load(folder), None);

    let mut acc = Acc::new(cache);
    acc.wdirs.push(DirRec {
        rel: String::new(),
        sig: DirSig::of(&root),
        racy: is_racy(walk_start, &root),
    });
    // Files are looked at a batch at a time, on several threads, and then taken in walk order.
    let mut found: Vec<PathBuf> = Vec::new();
    let known_now: &StatCache = cache;
    let take = |acc: &mut Acc, found: &mut Vec<PathBuf>| -> Result<()> {
        let trial = jig_store::Trial::current();
        let looked = par_collect(found.len(), |i| {
            let look = || look_at(folder, store, known_now, prev.as_ref(), &found[i]);
            match &trial {
                Some(trial) => trial.run(look),
                None => look(),
            }
        });
        for (path, looked) in found.drain(..).zip(looked) {
            acc.visit_file(folder, store, known_now, prev.as_ref(), &path, looked)?;
            if let Some(max) = known_now.entries.0
                && acc.wfiles.len() as u64 > max
            {
                return Err(JigError::invalid(tr!(es: "la carpeta pasa de {max} archivos ([intake] entries_per_commit de jigd.toml)", en: "the folder has more than {max} files ([intake] entries_per_commit in jigd.toml)"
                ))
                .with_details(serde_json::json!({"reason": "too_many_entries", "max": max})));
            }
        }
        Ok(())
    };
    for item in walker.build() {
        let ent = match item {
            Ok(e) => e,
            Err(err) if err.io_error().is_some_and(is_not_found) => continue,
            Err(err) => {
                // What the walk found before the error is judged first, as it came.
                take(&mut acc, &mut found)?;
                return Err(walk_error(&err));
            }
        };
        if ent.file_type().is_some_and(|t| t.is_dir()) {
            if ent.depth() > 0 {
                match (lstat(ent.path()), rel_of(folder, ent.path())) {
                    (Ok(st), Some(rel)) if st.kind == FileKind::Dir => acc.wdirs.push(DirRec {
                        rel: rel.to_string(),
                        sig: DirSig::of(&st),
                        racy: is_racy(now_ns(), &st),
                    }),
                    _ => acc.warm_ok = false,
                }
            }
            continue;
        }
        if ent.depth() > 0 {
            found.push(ent.into_path());
            if found.len() >= LOOK_BATCH {
                take(&mut acc, &mut found)?;
            }
        }
    }
    take(&mut acc, &mut found)?;

    // Before anything the walk collected is used: a walk cut short is not the folder.
    rules_outcome(&rules)?;
    if !acc.blocked.is_empty() {
        return Err(blocked_error(&acc.blocked));
    }
    acc.flush(store)?;
    let mut entries: BTreeMap<RelPath, Entry> = acc
        .wfiles
        .iter()
        .map(|f| (f.rel.clone(), f.entry))
        .collect();
    if add_empty_dirs(folder, &acc.wdirs, &mut entries)? && !acc.hash_only {
        // Every empty-directory entry names the content of no bytes: it must be in the store like any other.
        let existed = store.contains(&EntryKind::DIR_HASH);
        store.put_bytes(&[])?;
        if !existed && acc.seen_blobs.insert(EntryKind::DIR_HASH) {
            acc.new_blobs.push(EntryKind::DIR_HASH);
        }
    }
    if entries.len() < acc.wfiles.len() {
        refuse_two_spellings(&acc)?;
    }
    let manifest = Arc::new(build_manifest(entries)?);
    cache.replace(std::mem::take(&mut acc.next_cache));
    cache.warm = WarmSlot(if acc.warm_ok && acc.stats.skipped_special == 0 {
        remember(
            folder,
            store,
            walk_start,
            generated_before,
            acc.wdirs,
            acc.wfiles,
            &manifest,
        )
    } else {
        None
    });
    Ok(ScanOutcome {
        manifest,
        new_blobs: acc.new_blobs,
        stats: acc.stats,
        manifest_hash: None,
    })
}

/// Adds to a photo of `folder` what `base` holds that only a rule file of the folder hides: as in
/// Git, a versioned file stays versioned, so its changes are seen and, once it is gone, its deletion.
/// What the built-in names or jig's generated rules cover is not the folder's to claim. Whether
/// anything was added.
pub fn add_versioned(
    folder: &Path,
    store: &Store,
    cache: &StatCache,
    base: &Manifest,
    photo: &mut Manifest,
) -> Result<bool> {
    let files = versioned_files(folder, store, cache, base, photo)?;
    let added = !files.is_empty();
    for file in files {
        photo.insert(file.rel, file.entry);
    }
    Ok(added)
}

/// The files of `folder` that [`add_versioned`] adds to `photo`.
fn versioned_files(
    folder: &Path,
    store: &Store,
    cache: &StatCache,
    base: &Manifest,
    photo: &Manifest,
) -> Result<Vec<WFile>> {
    let mut names = jig_fs::Names::default();
    let mut there = Vec::new();
    // Both are in path order: one pass over the two instead of a search per file.
    let mut photographed = photo.entries.keys().peekable();
    'base: for (path, entry) in &base.entries {
        while photographed.next_if(|p| *p < path).is_some() {}
        if entry.kind == EntryKind::Dir || photographed.peek() == Some(&path) {
            continue;
        }
        // Never through a link, and only under the name the base gives it.
        for (end, _) in path.as_str().match_indices('/') {
            let above = folder.join(&path.as_str()[..end]);
            if !matches!(lstat(&above), Ok(st) if st.kind == FileKind::Dir) {
                continue 'base;
            }
        }
        let on_disk = path.to_fs_path(folder);
        if matches!(lstat(&on_disk), Ok(st) if matches!(st.kind, FileKind::File | FileKind::Symlink))
            && names.aliased(folder, path.as_str())?.is_none()
        {
            there.push(path);
        }
    }
    if there.is_empty() {
        return Ok(Vec::new());
    }
    let hidden = crate::apply::ignored_by_rule_files(folder, there)?;
    let mut acc = Acc::new(cache);
    for path in &hidden {
        let on_disk = path.to_fs_path(folder);
        let looked = look_at(folder, store, cache, None, &on_disk);
        acc.visit_file(folder, store, cache, None, &on_disk, looked)?;
    }
    if !acc.blocked.is_empty() {
        return Err(blocked_error(&acc.blocked));
    }
    acc.flush(store)?;
    Ok(acc.wfiles)
}

/// What a scan collects while it looks at files.
struct Acc {
    next_cache: BTreeMap<String, CacheEntry>,
    blocked: Vec<RelPath>,
    new_blobs: Vec<Hash>,
    seen_blobs: HashSet<Hash>,
    stats: ScanStats,
    wfiles: Vec<WFile>,
    wdirs: Vec<DirRec>,
    /// Files waiting to be read, in walk order.
    pending: Vec<Job>,
    /// Cleared by anything that makes the remembered state unsafe to keep.
    warm_ok: bool,
    /// New content this scan may still store.
    intake_left: u64,
    /// `.env` and key files are taken like any other.
    lets_secrets: bool,
    /// Nothing is stored ([`StatCache::set_hash_only`]).
    hash_only: bool,
    /// The files the disk spells other than their path, as `(path, raw)`.
    respelled: Vec<(String, String)>,
}

impl Default for Acc {
    fn default() -> Acc {
        Acc {
            next_cache: BTreeMap::new(),
            blocked: Vec::new(),
            new_blobs: Vec::new(),
            seen_blobs: HashSet::new(),
            stats: ScanStats::default(),
            wfiles: Vec::new(),
            wdirs: Vec::new(),
            pending: Vec::new(),
            respelled: Vec::new(),
            warm_ok: true,
            intake_left: u64::MAX,
            lets_secrets: false,
            hash_only: false,
        }
    }
}

/// Refuses, before any of them is stored, files that bring more than `left` bytes of contents the
/// store does not hold. They are hashed here only when their sizes alone would not fit.
fn admit(store: &Store, files: &[(&Path, u64)], left: u64) -> Result<()> {
    if files.iter().map(|f| f.1).sum::<u64>() <= left {
        return Ok(());
    }
    let mut new = 0u64;
    for (path, size) in files {
        if !store.blobs().holds_file(path)? {
            new = new.saturating_add(*size);
        }
    }
    if new <= left {
        return Ok(());
    }
    Err(JigError::invalid(tr!(es: "trae {new} bytes de contenido nuevo y caben {left} por operación ([intake] land_max_mb de jigd.toml); no se guardó y tu trabajo sigue en la carpeta: quita o añade a .jigignore lo que no sea código, o entra por partes", en: "it brings {new} bytes of new content and {left} fit per operation ([intake] land_max_mb in jigd.toml); it was not saved and your work is still in the folder: remove or add to .jigignore what is not code, or land in parts"
    ))
    .with_details(serde_json::json!({"reason": "land_too_large", "new_bytes": new, "max_bytes": left})))
}

impl Acc {
    fn new(cache: &StatCache) -> Acc {
        Acc {
            intake_left: cache.intake.0.unwrap_or(u64::MAX),
            lets_secrets: cache.lets_secrets.0,
            hash_only: cache.hash_only.0,
            ..Acc::default()
        }
    }

    /// Looks at one file or symlink the walker found: stat, hash (or reuse), record.
    fn visit_file(
        &mut self,
        folder: &Path,
        store: &Store,
        cache: &StatCache,
        prev: Option<&HashMap<&str, &WFile>>,
        path: &Path,
        looked: Looked,
    ) -> Result<()> {
        let st = match looked.st {
            Ok(st) => st,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let rel_fs = path
            .strip_prefix(folder)
            .map_err(|_| JigError::internal("walker returned a path outside the folder"))?;
        let rel = RelPath::from_path(rel_fs)?;
        if let Some(raw) = rel_fs.to_str()
            && jig_types::slashed(raw) != rel.as_str()
        {
            self.respelled
                .push((rel.as_str().to_string(), raw.to_string()));
        }
        match st.kind {
            FileKind::Dir => return Ok(()),
            FileKind::Other => {
                self.stats.skipped_special += 1;
                return Ok(());
            }
            FileKind::File | FileKind::Symlink => {}
        }
        if !self.lets_secrets
            && is_blocked_path(&rel)
            && !is_held(cache, &rel, path, st.kind == FileKind::Symlink)?
        {
            self.blocked.push(rel);
            return Ok(());
        }
        let is_link = st.kind == FileKind::Symlink;
        // Unchanged since the state we remember, which vouches for the content being stored.
        let same = prev
            .and_then(|p| p.get(rel.as_str()))
            .filter(|f| f.sig == FileSig::of(&st) && !f.racy && f.symlink == is_link)
            .map(|f| f.entry);
        if is_link {
            self.stats.symlinks += 1;
            let entry = match same {
                Some(entry) => entry,
                None => {
                    // Keeps the order of everything the scan stores: what was queued goes first.
                    self.flush(store)?;
                    let target = jig_fs::os::read_link(path)?;
                    let bytes = target.as_os_str().as_bytes();
                    let existed = self.hash_only || store.contains(&Hash::of(bytes));
                    let hash = match self.hash_only {
                        true => Hash::of(bytes),
                        false => store.put_bytes(bytes)?,
                    };
                    if !existed && self.seen_blobs.insert(hash) {
                        self.new_blobs.push(hash);
                    }
                    Entry {
                        mode: None,
                        kind: EntryKind::Symlink,
                        hash,
                        size: bytes.len() as u64,
                    }
                }
            };
            self.wfiles.push(WFile {
                rel,
                sig: FileSig::of(&st),
                symlink: true,
                racy: false,
                entry,
            });
            return Ok(());
        }
        self.stats.files += 1;
        let known = match same {
            Some(e) => Some(e.hash),
            None => looked.cached,
        };
        let Some(hash) = known else {
            // Read and stored later, with the others, in `flush`; its slot keeps the walk order.
            self.pending.push(Job {
                slot: self.wfiles.len(),
                path: path.to_path_buf(),
                st,
            });
            self.wfiles.push(WFile {
                rel,
                sig: FileSig::of(&st),
                symlink: false,
                racy: false,
                entry: Entry::empty_dir(),
            });
            return Ok(());
        };
        self.stats.cached += 1;
        self.next_cache.insert(
            rel.as_str().to_string(),
            CacheEntry {
                mtime_ns: st.mtime_ns,
                ctime_ns: st.ctime_ns,
                ino: st.ino,
                size: st.size,
                hash,
                racy: false,
            },
        );
        self.wfiles.push(WFile {
            rel,
            sig: FileSig::of(&st),
            symlink: false,
            racy: false,
            entry: Entry::file_with_mode(st.mode, hash, st.size),
        });
        Ok(())
    }

    /// Reads and stores the queued files (in parallel when there are enough) and fills their slots.
    /// The result is what reading them one by one in walk order would have given.
    fn flush(&mut self, store: &Store) -> Result<()> {
        let jobs = std::mem::take(&mut self.pending);
        if jobs.is_empty() {
            return Ok(());
        }
        if self.intake_left != u64::MAX {
            let files: Vec<_> = jobs.iter().map(|j| (j.path.as_path(), j.st.size)).collect();
            admit(store, &files, self.intake_left)?;
        }
        // The readers are other threads: they store under the trial of this one.
        let trial = jig_store::Trial::current();
        let hash_only = self.hash_only;
        let reads = par_collect_min(jobs.len(), PAR_READ_MIN, |i| {
            let read = || read_one(store, &jobs[i].path, jobs[i].st, hash_only);
            match &trial {
                Some(trial) => trial.run(read),
                None => read(),
            }
        });
        for (job, read) in jobs.iter().zip(reads) {
            let (hash, stable, is_new, now) = read?;
            self.stats.reread += 1;
            self.stats.bytes_read += stable.size;
            if is_new && self.seen_blobs.insert(hash) {
                self.new_blobs.push(hash);
                self.intake_left = self.intake_left.saturating_sub(stable.size);
            }
            let racy = is_racy(now, &stable);
            let f = &mut self.wfiles[job.slot];
            self.next_cache.insert(
                f.rel.as_str().to_string(),
                CacheEntry {
                    mtime_ns: stable.mtime_ns,
                    ctime_ns: stable.ctime_ns,
                    ino: stable.ino,
                    size: stable.size,
                    hash,
                    racy,
                },
            );
            f.sig = FileSig::of(&stable);
            f.racy = racy;
            f.entry = Entry::file_with_mode(job.st.mode, hash, stable.size);
        }
        Ok(())
    }
}

/// Which directories a partial walk looks inside.
struct Prune {
    /// Directories the old state knows.
    known: HashSet<String>,
    /// Directories whose listing is read again, and their ancestors (the walk has to pass through).
    through: HashSet<String>,
    /// Known directories the walk found but did not enter.
    kept: Arc<Mutex<HashSet<String>>>,
}

/// The rule files over their budget, found while walking: the scan fails with it.
type RulesFailure = Arc<Mutex<Option<JigError>>>;

fn rules_outcome(failure: &RulesFailure) -> Result<()> {
    let taken = failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    taken.map_or(Ok(()), Err)
}

fn build_walker(
    folder: &Path,
    generated: Generated,
    prune: Option<Prune>,
) -> (WalkBuilder, RulesFailure) {
    let root_path = folder.to_path_buf();
    let mut walker = WalkBuilder::new(folder);
    // The rule files are matched here and not by the walker, which would open them through a link
    // and read them without a limit.
    let rules = Mutex::new(RuleSet::without_generated(folder));
    let failure = RulesFailure::default();
    let failed = failure.clone();
    walker
        .standard_filters(false)
        .hidden(false)
        .parents(false)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let mut failed = failed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Nothing more is looked at once the rules cannot be applied.
            if failed.is_some() {
                return false;
            }
            if let Ok(below) = e.path().strip_prefix(&root_path) {
                let verdict = rules
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .ignores_entry(below, e.file_type().is_some_and(|t| t.is_dir()));
                match verdict {
                    Ok(true) => return false,
                    Ok(false) => {}
                    Err(error) => {
                        *failed = Some(error);
                        return false;
                    }
                }
            }
            let rel = rel_of(&root_path, e.path());
            let rel = rel.as_deref();
            if !generated.is_empty() && rel.is_some_and(|rel| generated.covers(rel)) {
                return false;
            }
            let Some(name) = e.file_name().to_str() else {
                return true;
            };
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            if is_apply_temp_name(name) && !is_dir {
                let _ = std::fs::remove_file(e.path());
            }
            if is_builtin_ignored_name(name) {
                return false;
            }
            if let (Some(p), Some(rel), true) = (&prune, rel, is_dir)
                && p.known.contains(rel)
                && !p.through.contains(rel)
            {
                if let Ok(mut kept) = p.kept.lock() {
                    kept.insert(rel.to_string());
                }
                return false;
            }
            true
        });
    (walker, failure)
}

/// Whether `dir` holds nothing at all on disk (not even ignored files).
fn is_empty_on_disk(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none())
}

/// Records every directory that holds nothing at all (not even ignored files) as an empty-directory entry.
///
/// A directory is a candidate only when no scanned path lies below it; the disk confirms it is empty.
fn add_empty_dirs(
    folder: &Path,
    dirs: &[DirRec],
    entries: &mut BTreeMap<RelPath, Entry>,
) -> Result<bool> {
    if dirs.is_empty() {
        return Ok(false);
    }
    let mut occupied: HashSet<&str> = HashSet::new();
    for path in entries.keys() {
        let s = path.as_str();
        for (i, _) in s.match_indices('/') {
            occupied.insert(&s[..i]);
        }
    }
    let mut found = Vec::new();
    for d in dirs.iter().skip(1) {
        let Ok(rel) = RelPath::new(&d.rel) else {
            continue;
        };
        if occupied.contains(rel.as_str()) || is_blocked_path(&rel) {
            continue;
        }
        if is_empty_on_disk(&folder.join(&d.rel)) {
            found.push(rel);
        }
    }
    let any = !found.is_empty();
    for rel in found {
        entries.insert(rel, Entry::empty_dir());
    }
    Ok(any)
}

/// Builds a manifest.
pub(crate) fn build_manifest(entries: BTreeMap<RelPath, Entry>) -> Result<Manifest> {
    Manifest::from_entries(entries)
}

/// Two files of the disk that are one path once normalized: neither is taken, rather than one.
fn refuse_two_spellings(acc: &Acc) -> Result<()> {
    let mut seen = HashSet::new();
    let Some(twice) = acc.wfiles.iter().find(|f| !seen.insert(f.rel.as_str())) else {
        return Ok(());
    };
    let path = twice.rel.as_str();
    let mut raws: Vec<&str> = (acc.respelled.iter())
        .filter(|(nfc, _)| nfc == path)
        .map(|(_, raw)| raw.as_str())
        .collect();
    if raws.len() < 2 {
        raws.push(path);
    }
    match raws[..] {
        [a, b, ..] => Err(spelling_collision(a, b)),
        _ => Ok(()),
    }
}

/// Whether what is at `path` is what the caller said the trunk holds there. Only security-named
/// files of a project that stops them get here, so reading them again costs little.
fn is_held(cache: &StatCache, rel: &RelPath, path: &Path, link: bool) -> Result<bool> {
    let Some(held) = cache.held.0.get(rel.as_str()) else {
        return Ok(false);
    };
    let hash = if link {
        Hash::of(jig_fs::os::read_link(path)?.as_os_str().as_bytes())
    } else {
        Hash::of_reader(std::fs::File::open(path)?)?
    };
    Ok(held.contains(&(link, hash)))
}

fn blocked_error(blocked: &[RelPath]) -> JigError {
    let names: Vec<&str> = blocked.iter().map(RelPath::as_str).collect();
    JigError::new(
        ErrorCode::BlockedPath,
        crate::rules::blocked_message(&names),
    )
    .with_details(serde_json::json!({ "paths": names }))
}

/// `path` under `folder`, as a tree writes it.
fn rel_of<'a>(folder: &Path, path: &'a Path) -> Option<Cow<'a, str>> {
    let below = path.strip_prefix(folder).ok()?.to_str()?;
    Some(jig_types::slashed(below))
}

fn is_not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

fn walk_error(err: &ignore::Error) -> JigError {
    let code = if err.io_error().is_some() {
        ErrorCode::Io
    } else {
        ErrorCode::InvalidArgument
    };
    JigError::new(code, format!("cannot scan the folder: {err}"))
}

/// Stores the file and returns its hash plus the stat taken after reading, retrying if it changed meanwhile.
fn read_stable(
    store: &Store,
    path: &Path,
    mut before: Stat,
    hash_only: bool,
) -> Result<(Hash, Stat, bool)> {
    let mut is_new = false;
    for _ in 0..READ_ATTEMPTS {
        let (hash, new) = match hash_only {
            true => (Hash::of_reader(std::fs::File::open(path)?)?, false),
            false => store.put_file_flagged(path)?,
        };
        is_new |= new;
        let after = lstat(path)?;
        if after.kind == FileKind::File
            && after.mtime_ns == before.mtime_ns
            && after.size == before.size
            && after.ino == before.ino
        {
            return Ok((hash, after, is_new));
        }
        before = after;
    }
    Err(JigError::new(
        ErrorCode::Busy,
        format!("{} keeps changing while it is read", path.display()),
    )
    .server_path(path))
}

/// Builds the warm state of a scan that just finished, `None` if an ignore-rule file is too recent to
/// trust (it may have been edited while the walk was reading it).
fn remember(
    folder: &Path,
    store: &Store,
    walk_start: i64,
    generated: ListSigs,
    dirs: Vec<DirRec>,
    files: Vec<WFile>,
    manifest: &Arc<Manifest>,
) -> Option<Warm> {
    let rules = rule_files(folder, dirs.iter().map(|d| d.rel.as_str()), walk_start)?;
    Some(Warm {
        folder: folder.to_path_buf(),
        store_dir: store.dir().to_path_buf(),
        epoch: epoch(),
        dirs,
        rules,
        generated,
        files,
        manifest: manifest.clone(),
        manifest_hash: None,
    })
}

/// The ignore-rule files that exist in `dirs` with their signatures; `None` if one is too recent to
/// trust (compared with `now`).
fn rule_files<'a>(
    folder: &Path,
    dirs: impl Iterator<Item = &'a str>,
    now: i64,
) -> Option<Vec<(String, FileSig)>> {
    let dirs: Vec<&str> = dirs.collect();
    let found = par_collect(dirs.len(), |i| {
        let mut v: Vec<(String, FileSig, bool)> = Vec::new();
        for name in RULE_FILES {
            let rel = if dirs[i].is_empty() {
                name.to_string()
            } else {
                format!("{}/{name}", dirs[i])
            };
            if let Ok(st) = lstat(&join(folder, &rel))
                && st.kind == FileKind::File
            {
                v.push((rel, FileSig::of(&st), is_racy(now, &st)));
            }
        }
        v
    });
    let mut rules = Vec::new();
    for (rel, sig, racy) in found.into_iter().flatten() {
        if racy {
            return None;
        }
        rules.push((rel, sig));
    }
    Some(rules)
}

enum Warmth {
    Done(ScanOutcome<Arc<Manifest>>),
    /// The full walk is needed; the old state (if any) can still vouch for unchanged files.
    Full(Option<Warm>),
}

/// What listing the changed directories again found.
struct Plan {
    /// Per old file: it was in a directory that was listed again (or removed), so the listing replaces it.
    drop: Vec<bool>,
    /// Directories that no longer exist, with everything below them.
    removed: HashSet<String>,
    /// New signatures of the directories that were listed again.
    updated: HashMap<String, (DirSig, bool)>,
    /// Directories that did not exist before.
    fresh: Vec<DirRec>,
}

/// Lists again only the directories whose signature changed (`readdir`, with the ignore rules of
/// their ancestors) and describes the difference with the old state. `None` when the state cannot
/// explain what the disk shows: the caller then does the full walk.
fn relist(
    folder: &Path,
    store: &Store,
    cache: &StatCache,
    warm: &Warm,
    checked: &Checked,
    acc: &mut Acc,
) -> Result<Option<Plan>> {
    let targets: HashSet<String> = checked
        .changed_dirs
        .iter()
        .map(|&i| warm.dirs[i].rel.clone())
        .collect();
    if targets.is_empty() || targets.len() > MAX_RELISTED_DIRS {
        return Ok(None);
    }
    let known: HashSet<String> = warm.dirs.iter().map(|d| d.rel.clone()).collect();
    let mut through: HashSet<String> = HashSet::new();
    through.insert(String::new());
    for t in &targets {
        let mut cur = t.as_str();
        loop {
            through.insert(cur.to_string());
            if cur.is_empty() {
                break;
            }
            cur = parent_of(cur);
        }
    }
    let kept = Arc::new(Mutex::new(HashSet::new()));
    let (walker, rules) = build_walker(
        folder,
        Generated::load(folder),
        Some(Prune {
            known: known.clone(),
            through,
            kept: kept.clone(),
        }),
    );
    let prev: HashMap<&str, &WFile> = warm
        .files
        .iter()
        .filter(|f| targets.contains(parent_of(f.rel.as_str())))
        .map(|f| (f.rel.as_str(), f))
        .collect();

    let mut updated: HashMap<String, (DirSig, bool)> = HashMap::new();
    if targets.contains("") {
        let st = lstat(folder)?;
        updated.insert(String::new(), (DirSig::of(&st), is_racy(now_ns(), &st)));
    }
    let mut yielded: HashSet<String> = HashSet::new();
    let mut fresh: Vec<DirRec> = Vec::new();
    let mut fresh_set: HashSet<String> = HashSet::new();
    for item in walker.build() {
        let ent = match item {
            Ok(e) => e,
            Err(err) if err.io_error().is_some_and(is_not_found) => continue,
            Err(err) => return Err(walk_error(&err)),
        };
        if ent.depth() == 0 {
            continue;
        }
        let Some(rel) = rel_of(folder, ent.path()) else {
            return Ok(None);
        };
        let rel = rel.as_ref();
        let parent = parent_of(rel);
        if ent.file_type().is_some_and(|t| t.is_dir()) {
            if known.contains(rel) {
                if targets.contains(rel) {
                    match lstat(ent.path()) {
                        Ok(st) if st.kind == FileKind::Dir => {
                            updated
                                .insert(rel.to_string(), (DirSig::of(&st), is_racy(now_ns(), &st)));
                        }
                        _ => return Ok(None),
                    }
                }
                yielded.insert(rel.to_string());
                continue;
            }
            if !targets.contains(parent) && !fresh_set.contains(parent) {
                return Ok(None);
            }
            match lstat(ent.path()) {
                Ok(st) if st.kind == FileKind::Dir => fresh.push(DirRec {
                    rel: rel.to_string(),
                    sig: DirSig::of(&st),
                    racy: is_racy(now_ns(), &st),
                }),
                _ => return Ok(None),
            }
            fresh_set.insert(rel.to_string());
            yielded.insert(rel.to_string());
        } else if targets.contains(parent) || fresh_set.contains(parent) {
            let looked = look_at(folder, store, cache, Some(&prev), ent.path());
            acc.visit_file(folder, store, cache, Some(&prev), ent.path(), looked)?;
        }
    }
    rules_outcome(&rules)?;
    if !acc.blocked.is_empty() {
        return Err(blocked_error(&acc.blocked));
    }
    if acc.stats.skipped_special > 0 || targets.iter().any(|t| !updated.contains_key(t)) {
        return Ok(None);
    }

    // Known directories under a listed one that the listing no longer shows are gone, with their subtree.
    let kept = kept.lock().map(|k| k.clone()).unwrap_or_default();
    let roots: Vec<&str> = warm
        .dirs
        .iter()
        .map(|d| d.rel.as_str())
        .filter(|r| {
            !r.is_empty()
                && targets.contains(parent_of(r))
                && !yielded.contains(*r)
                && !kept.contains(*r)
        })
        .collect();
    let under = |d: &str| {
        roots
            .iter()
            .any(|r| d == *r || d.strip_prefix(r).is_some_and(|x| x.starts_with('/')))
    };
    let removed: HashSet<String> = known.iter().filter(|d| under(d)).cloned().collect();
    if checked
        .missing_dirs
        .iter()
        .any(|&i| !removed.contains(&warm.dirs[i].rel))
    {
        return Ok(None);
    }

    // A rule file that appeared, vanished or changed in a listed directory changes what the
    // directories below it hold.
    let listed: Vec<&str> = targets
        .iter()
        .map(String::as_str)
        .chain(fresh.iter().map(|d| d.rel.as_str()))
        .collect();
    let mut now_rules = rule_files(folder, listed.iter().copied(), i64::MAX).unwrap_or_default();
    now_rules.sort_by(|a, b| a.0.cmp(&b.0));
    let mut old_rules: Vec<(String, FileSig)> = warm
        .rules
        .iter()
        .filter(|(rel, _)| targets.contains(parent_of(rel)))
        .cloned()
        .collect();
    old_rules.sort_by(|a, b| a.0.cmp(&b.0));
    if now_rules != old_rules {
        return Ok(None);
    }

    acc.flush(store)?;
    let drop = warm
        .files
        .iter()
        .map(|f| {
            let p = parent_of(f.rel.as_str());
            targets.contains(p) || removed.contains(p)
        })
        .collect();
    Ok(Some(Plan {
        drop,
        removed,
        updated,
        fresh,
    }))
}

/// The scan of a folder the cache remembers (see `warm`).
fn scan_warm(
    folder: &Path,
    store: &Store,
    cache: &mut StatCache,
    only: Option<&Only<'_>>,
) -> Result<Warmth> {
    let Some(mut warm) = cache.warm.0.take() else {
        return Ok(Warmth::Full(None));
    };
    let Some(checked) = warm.check(folder, store.dir(), only) else {
        return Ok(Warmth::Full(Some(warm)));
    };
    let mut acc = Acc::new(cache);
    let plan = if checked.changed_dirs.is_empty() && checked.missing_dirs.is_empty() {
        None
    } else {
        match relist(folder, store, cache, &warm, &checked, &mut acc)? {
            Some(plan) => Some(plan),
            None => return Ok(Warmth::Full(Some(warm))),
        }
    };
    let dropped = |i: usize| plan.as_ref().is_some_and(|p| p.drop[i]);
    // A file that vanished from a directory nobody listed again is something the state cannot explain.
    if checked
        .files
        .iter()
        .enumerate()
        .any(|(i, v)| matches!(v, Verdict::Stale) && !dropped(i))
    {
        return Ok(Warmth::Full(Some(warm)));
    }

    let mut stats = acc.stats;
    let mut new_blobs = std::mem::take(&mut acc.new_blobs);
    let mut seen_blobs: HashSet<Hash> = new_blobs.iter().copied().collect();
    let mut changed = false;
    // The files to read again are read together; the loop below applies them in the same order.
    // Not those the cache already knows as they are now (`apply` just wrote them).
    let known: HashMap<usize, Hash> = checked
        .files
        .iter()
        .enumerate()
        .filter_map(|(i, v)| match v {
            Verdict::Changed(st) if !warm.files[i].symlink => cache
                .lookup(warm.files[i].rel.as_str(), st)
                .filter(|h| store.has_content(h, st.size))
                .map(|h| (i, h)),
            _ => None,
        })
        .collect();
    let todo: Vec<(PathBuf, Stat)> = checked
        .files
        .iter()
        .enumerate()
        .filter(|(i, _)| !plan.as_ref().is_some_and(|p| p.drop[*i]) && !known.contains_key(i))
        .filter_map(|(i, v)| match v {
            Verdict::Changed(st) if !warm.files[i].symlink => {
                Some((folder.join(warm.files[i].rel.as_str()), *st))
            }
            _ => None,
        })
        .collect();
    if acc.intake_left != u64::MAX {
        let files: Vec<_> = todo
            .iter()
            .map(|(path, st)| (path.as_path(), st.size))
            .collect();
        admit(store, &files, acc.intake_left)?;
    }
    let mut reads = par_collect_min(todo.len(), PAR_READ_MIN, |i| {
        read_one(store, &todo[i].0, todo[i].1, false)
    })
    .into_iter();
    for (i, verdict) in checked.files.into_iter().enumerate() {
        if plan.as_ref().is_some_and(|p| p.drop[i]) {
            continue;
        }
        let f = &mut warm.files[i];
        if f.symlink {
            stats.symlinks += 1;
            continue;
        }
        stats.files += 1;
        let Verdict::Changed(st) = verdict else {
            stats.cached += 1;
            continue;
        };
        if let Some(&hash) = known.get(&i) {
            stats.cached += 1;
            let entry = Entry::file_with_mode(st.mode, hash, st.size);
            if entry != f.entry {
                changed = true;
                Arc::make_mut(&mut warm.manifest)
                    .entries
                    .insert(f.rel.clone(), entry);
            }
            f.sig = FileSig::of(&st);
            f.racy = false;
            f.entry = entry;
            continue;
        }
        let Some(read) = reads.next() else {
            return Err(JigError::internal("a file to read again has no result"));
        };
        let (hash, stable, is_new, now) = read?;
        stats.reread += 1;
        stats.bytes_read += stable.size;
        if is_new && seen_blobs.insert(hash) {
            new_blobs.push(hash);
        }
        let racy = is_racy(now, &stable);
        let entry = Entry::file_with_mode(stable.mode, hash, stable.size);
        if entry != f.entry {
            changed = true;
            Arc::make_mut(&mut warm.manifest)
                .entries
                .insert(f.rel.clone(), entry);
        }
        f.sig = FileSig::of(&stable);
        f.racy = racy;
        f.entry = entry;
        cache.put_entry(
            f.rel.as_str().to_string(),
            CacheEntry {
                mtime_ns: stable.mtime_ns,
                ctime_ns: stable.ctime_ns,
                ino: stable.ino,
                size: stable.size,
                hash,
                racy,
            },
        );
    }
    if let Some(plan) = plan {
        cache.walks.1 += 1;
        let old = std::mem::take(&mut warm.files);
        let mut files: Vec<WFile> = Vec::with_capacity(old.len() + acc.wfiles.len());
        for (f, gone) in old.into_iter().zip(plan.drop) {
            if !gone {
                files.push(f);
                continue;
            }
            changed |= Arc::make_mut(&mut warm.manifest)
                .entries
                .remove(&f.rel)
                .is_some();
            if !acc.next_cache.contains_key(f.rel.as_str()) {
                cache.remove_entry(f.rel.as_str());
            }
        }
        for f in &acc.wfiles {
            changed |= Arc::make_mut(&mut warm.manifest)
                .entries
                .insert(f.rel.clone(), f.entry)
                != Some(f.entry);
        }
        files.append(&mut acc.wfiles);
        warm.files = files;
        warm.dirs.retain(|d| !plan.removed.contains(&d.rel));
        for d in &mut warm.dirs {
            if let Some((sig, racy)) = plan.updated.get(&d.rel) {
                d.sig = *sig;
                d.racy = *racy;
            }
        }
        // Empty directories are manifest entries: those that vanished go, and a listed directory is
        // empty or not according to the disk.
        for gone in &plan.removed {
            // A directory replaced by a file of the same name leaves that file's entry in place.
            if let Ok(rel) = RelPath::new(gone)
                && warm
                    .manifest
                    .entries
                    .get(&rel)
                    .is_some_and(|e| e.kind == EntryKind::Dir)
            {
                Arc::make_mut(&mut warm.manifest).entries.remove(&rel);
                changed = true;
            }
        }
        let listed: Vec<&str> = plan
            .updated
            .keys()
            .map(String::as_str)
            .chain(plan.fresh.iter().map(|d| d.rel.as_str()))
            .filter(|r| !r.is_empty())
            .collect();
        for dir in listed {
            let Ok(rel) = RelPath::new(dir) else { continue };
            if is_blocked_path(&rel) {
                continue;
            }
            if is_empty_on_disk(&folder.join(dir)) {
                let existed = store.contains(&EntryKind::DIR_HASH);
                store.put_bytes(&[])?;
                if !existed && seen_blobs.insert(EntryKind::DIR_HASH) {
                    new_blobs.push(EntryKind::DIR_HASH);
                }
                changed |= Arc::make_mut(&mut warm.manifest)
                    .entries
                    .insert(rel, Entry::empty_dir())
                    != Some(Entry::empty_dir());
            } else if warm
                .manifest
                .entries
                .get(&rel)
                .is_some_and(|e| e.kind == EntryKind::Dir)
            {
                Arc::make_mut(&mut warm.manifest).entries.remove(&rel);
                changed = true;
            }
        }
        warm.dirs.extend(plan.fresh);
        warm.rules
            .retain(|(rel, _)| !plan.removed.contains(parent_of(rel)));
        for (rel, entry) in std::mem::take(&mut acc.next_cache) {
            cache.put_entry(rel, entry);
        }
    }
    if changed {
        warm.manifest_hash = None;
    }
    let out = ScanOutcome {
        manifest: warm.manifest.clone(),
        new_blobs,
        stats,
        manifest_hash: warm.manifest_hash,
    };
    cache.warm = WarmSlot(Some(warm));
    Ok(Warmth::Done(out))
}

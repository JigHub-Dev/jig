//! The files of the trunk tip put at once into a new folder of a project without a template.
//!
//! Where a whole directory can be cloned (macOS, APFS) the tip is written once into a prepared tree
//! in the project's cache and each new folder is one clone of it. Elsewhere the files are written
//! straight into the folder, several at a time. Its files are flushed before it is handed out.
//! Either way the folder is nobody's until its card says so: a start cut halfway is thrown away.

// lang:file

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_fs::os::OsStrExt;
use jig_fs::{Stat, lstat, set_mtime_ns};
use jig_store::Store;
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath, Result};

use crate::util::crash_point;

const MAX_THREADS: usize = 8;

/// Longer than the time in which the stat cache does not trust what it sees of a file just written.
const SETTLE: Duration = Duration::from_millis(60);

/// Up to this many files of a template folder too fresh to be trusted are left for the scan to
/// read, which costs less than waiting for them.
const FEW_FRESH: usize = 500;

/// Above this a file of a template folder is left for the scan, not held in memory here.
const HELD_READ_MAX: u64 = 8 << 20;

/// The calls of [`in_parallel`] running now, of all projects: they divide the cores.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// How the disk shows a file just placed, with the hash of its content.
pub(crate) type Stamp = (RelPath, Hash, Stat);

/// The prepared tree of one trunk.
#[derive(Debug, Default)]
pub(crate) struct TreeCache {
    prepared: RwLock<Option<Prepared>>,
}

#[derive(Debug)]
struct Prepared {
    of: Hash,
    dir: PathBuf,
    /// Every entry of the tree as it was left. One that shows otherwise was written by somebody.
    seen: Vec<(PathBuf, Stat)>,
    /// When the last look at all of them began, and what it found.
    looked: Mutex<Option<(Instant, bool)>>,
}

impl Prepared {
    /// Whether nobody has written into the tree, as of some moment after `asked`: the starts that
    /// wait together share one look.
    fn is_as_made(&self, asked: Instant) -> bool {
        let mut looked = self.looked.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((began, as_made)) = *looked
            && began > asked
        {
            return as_made;
        }
        let began = Instant::now();
        let as_made = in_parallel(&self.seen, |(path, was)| Ok(lstat(path)? == *was))
            .is_ok_and(|same| same.into_iter().all(|s| s));
        *looked = Some((began, as_made));
        as_made
    }
}

/// `f` of each item, in order, on this thread and as many others as its share of the cores allows.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let running = RUNNING.fetch_add(1, Ordering::Relaxed) + 1;
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let threads = (cores * 2 / running).clamp(1, MAX_THREADS);
    let size = items.len().div_ceil(threads).max(1);
    let run = |part: &[T]| part.iter().map(&f).collect::<Result<Vec<R>>>();
    let done = std::thread::scope(|s| {
        let mut chunks = items.chunks(size);
        let first = chunks.next().unwrap_or_default();
        // A thread that cannot be made is work this one does.
        let others: Vec<_> = chunks
            .map(|part| {
                let spawned = std::thread::Builder::new().spawn_scoped(s, move || run(part));
                spawned.map_err(|_| run(part))
            })
            .collect();
        let mut out = run(first)?;
        for other in others {
            out.extend(match other {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|p| std::panic::resume_unwind(p))?,
                Err(here) => here?,
            });
        }
        Ok(out)
    });
    RUNNING.fetch_sub(1, Ordering::Relaxed);
    done
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// The directories and the other entries of a tree, parents before what is in them.
fn split(tree: &Manifest) -> (BTreeSet<RelPath>, Vec<(&RelPath, &Entry)>) {
    let mut dirs = BTreeSet::new();
    let mut others = Vec::new();
    for (path, entry) in &tree.entries {
        match entry.kind {
            EntryKind::Dir => {
                dirs.insert(path.clone());
            }
            _ => others.push((path, entry)),
        }
        let mut up = path.parent();
        while let Some(dir) = up {
            up = dir.parent();
            if !dirs.insert(dir) {
                break;
            }
        }
    }
    (dirs, others)
}

/// Writes `tree` into `dir`, which is made here: what an apply from nothing leaves. Nothing is
/// flushed.
fn write_tree(from: &Source, dir: &Path) -> Result<()> {
    let &Source {
        store,
        rules,
        tree,
        preserve_mtime,
        ..
    } = from;
    std::fs::create_dir_all(dir)?;
    (rules.writable)(dir, tree)?;
    let (dirs, others) = split(tree);
    for path in &dirs {
        std::fs::create_dir(path.to_fs_path(dir))?;
    }
    in_parallel(&others, |(path, entry)| {
        let target = path.to_fs_path(dir);
        if entry.kind == EntryKind::Symlink {
            let to = store.read(&entry.hash)?;
            jig_fs::os::symlink(OsStr::from_bytes(&to), &target)?;
            return Ok(());
        }
        let stored = (store.blobs().copy_content_to(&entry.hash, &target)).map_err(|e| {
            e.in_file(&target.display().to_string())
                .server_path(&target)
        })?;
        // Never set-user-ID or set-group-ID from a manifest.
        jig_fs::os::set_mode(&target, entry.file_mode().unwrap_or(0o644) & 0o1777)?;
        set_mtime_ns(&target, if preserve_mtime { stored } else { now_ns() })?;
        Ok(())
    })?;
    jig_fs::verify_names(dir, tree.entries.keys().map(RelPath::as_str))?;
    Ok(())
}

fn age_ns(shown: &Stat) -> i64 {
    now_ns().saturating_sub(shown.mtime_ns.max(shown.ctime_ns))
}

/// Waits out the youngest of `files` when so many were written just now that reading them in the
/// scan would cost more. A clone of a large folder takes long enough that few are.
fn wait_if_many_fresh(files: &[(&RelPath, &Entry)], folder: &Path) -> Result<()> {
    let settle = SETTLE.as_nanos() as i64;
    let ages = in_parallel(files, |(at, _)| {
        Ok(lstat(&at.to_fs_path(folder)).ok().map(|s| age_ns(&s)))
    })?;
    let fresh: Vec<i64> = ages.into_iter().flatten().filter(|a| *a < settle).collect();
    if fresh.len() > FEW_FRESH
        && let Some(youngest) = fresh.iter().min()
    {
        let left = settle.saturating_sub(*youngest).clamp(0, settle);
        std::thread::sleep(Duration::from_nanos(left.unsigned_abs()));
    }
    Ok(())
}

/// Puts on disk the files and directories of `tree` under `dir`, and nothing else: flushing the
/// whole filesystem waits for whatever anyone else has written, which with agents compiling beside
/// it costs more than the files do.
fn flush(tree: &Manifest, dir: &Path) -> Result<()> {
    let (dirs, others) = split(tree);
    let files: Vec<PathBuf> = (others.iter())
        .filter(|(_, e)| e.kind != EntryKind::Symlink)
        .map(|(p, _)| p.to_fs_path(dir))
        .collect();
    let mut dirs: Vec<PathBuf> = dirs.iter().map(|d| d.to_fs_path(dir)).collect();
    dirs.push(dir.to_path_buf());
    jig_fs::flush_batch(dir, &files, &dirs)?;
    Ok(())
}

/// For a folder just cloned from a template: the files that hold what `tree` says, which the store
/// therefore has, so that the scan does not take each of them in again only to find it there. They
/// are only read; anything else is the scan's, as ever.
pub(crate) fn stamp_held(tree: &Manifest, folder: &Path) -> Result<Vec<Stamp>> {
    let files: Vec<(&RelPath, &Entry)> = (tree.entries.iter())
        .filter(|(_, e)| matches!(e.kind, EntryKind::File { .. }) && e.size <= HELD_READ_MAX)
        .collect();
    wait_if_many_fresh(&files, folder)?;
    let stamps = in_parallel(&files, |(at, entry)| {
        let full = at.to_fs_path(folder);
        // Looked at before it is read: a write in between shows as a change later.
        let Ok(shown) = lstat(&full) else {
            return Ok(None);
        };
        if shown.kind != jig_fs::FileKind::File
            || shown.size != entry.size
            || age_ns(&shown) < SETTLE.as_nanos() as i64
        {
            return Ok(None);
        }
        let same = std::fs::read(&full).is_ok_and(|bytes| Hash::of(&bytes) == entry.hash);
        Ok(same.then(|| ((*at).clone(), entry.hash, shown)))
    })?;
    Ok(stamps.into_iter().flatten().collect())
}

/// What a folder's own rules say about a tree, handed in by whoever owns folders: the engine reads
/// no rules itself.
pub(crate) struct Rules {
    /// Fails for a tree this system cannot write under that path.
    pub writable: fn(&Path, &Manifest) -> Result<()>,
    /// Whether the rules of the folder at that path would leave one of the tree's names out.
    pub leaves_out: fn(&Path, &Manifest) -> Result<bool>,
}

/// The tree a new folder is to hold, and what is needed to write it.
pub(crate) struct Source<'a> {
    pub store: &'a Store,
    pub rules: &'a Rules,
    pub tree: &'a Manifest,
    /// Its stored manifest.
    pub of: Hash,
    pub preserve_mtime: bool,
}

impl TreeCache {
    /// Makes `path` hold the tree of `from`, and says how each file shows. `None`, with nothing
    /// made, when the tree asks for the care of an apply: the folder's rules would leave one of its
    /// names out, or `path` is already there.
    pub(crate) fn check_out(
        &self,
        from: &Source,
        cache: &Path,
        path: &Path,
    ) -> Result<Option<Vec<Stamp>>> {
        let &Source {
            rules,
            tree,
            preserve_mtime,
            ..
        } = from;
        if !cfg!(any(target_os = "macos", target_os = "linux"))
            || std::fs::symlink_metadata(path).is_ok()
            || (rules.leaves_out)(path, tree)?
        {
            return Ok(None);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let cloned = cfg!(target_os = "macos") && self.clone_prepared(from, cache, path)?;
        if !cloned {
            write_tree(from, path)?;
        }
        crash_point("start_placed");
        let (_, others) = split(tree);
        if cloned {
            // A clone keeps the times of the prepared tree; a file written now has the time of now.
            in_parallel(&others, |(at, entry)| {
                if entry.kind == EntryKind::Symlink || !preserve_mtime {
                    set_mtime_ns(&at.to_fs_path(path), now_ns())?;
                }
                Ok(())
            })?;
        }
        // What the files show is taken once they have settled, and they settle during the flush.
        let written = Instant::now();
        // Every file and directory is flushed before the card says ready, the cloned ones too: the
        // system documents `fsync` per file, not that a clone or its root's flush commits the rest.
        flush(tree, path)?;
        std::thread::sleep(SETTLE.saturating_sub(written.elapsed()));
        let stamps = in_parallel(&others, |(at, entry)| {
            if entry.kind == EntryKind::Symlink {
                return Ok(None);
            }
            let shown = lstat(&at.to_fs_path(path))?;
            Ok((shown.size == entry.size).then(|| ((*at).clone(), entry.hash, shown)))
        })?;
        Ok(Some(stamps.into_iter().flatten().collect()))
    }

    /// Clones the prepared tree of `of` to `path`, making it first if the one there is of another
    /// tree or was written into. `false` when the disk cannot: nothing is at `path`.
    fn clone_prepared(&self, from: &Source, cache: &Path, path: &Path) -> Result<bool> {
        let &Source { tree, of, .. } = from;
        let asked = Instant::now();
        for _ in 0..2 {
            {
                let held = self.prepared.read().unwrap_or_else(PoisonError::into_inner);
                if let Some(p) = held.as_ref().filter(|p| p.of == of && p.is_as_made(asked)) {
                    return Ok(jig_fs::clone_dir(&p.dir, path).is_ok());
                }
            }
            let mut held = self
                .prepared
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            // Another start made it while this one waited.
            if held
                .as_ref()
                .is_some_and(|p| p.of == of && p.is_as_made(asked))
            {
                continue;
            }
            // Whatever is there, of this server or of one before it, goes: none of it is trusted.
            *held = None;
            match std::fs::remove_dir_all(cache) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Ok(false),
                _ => {}
            }
            let dir = cache.join(of.to_hex());
            if write_tree(from, &dir).is_err() {
                // Written into the folder itself, the same failure names the folder.
                return Ok(false);
            }
            flush(tree, &dir)?;
            let (dirs, others) = split(tree);
            let mut seen = vec![(dir.clone(), lstat(&dir)?)];
            for at in dirs.iter().chain(others.iter().map(|(p, _)| *p)) {
                let full = at.to_fs_path(&dir);
                let shown = lstat(&full)?;
                seen.push((full, shown));
            }
            *held = Some(Prepared {
                of,
                dir,
                seen,
                looked: Mutex::new(None),
            });
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests;

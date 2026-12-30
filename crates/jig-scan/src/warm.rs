//! The "scanned folder": what a long-lived process (the server) remembers about the last scan of a
//! folder, so that the next scan only has to check what could have changed.
//!
//! No file watcher is involved (design v5 dropped continuous capture, and a lost event would make a
//! diff wrong). The state is only a *hint that is always checked against the disk*: a scan with warm
//! state `lstat`s, in parallel, every directory that was walked, every ignore-rule file and every file,
//! and trusts the remembered listing only when all of them still carry the signature they had. A
//! directory's modification time changes when an entry is created, removed or renamed in it, so an
//! unchanged directory has the same names; a file whose signature changed is read again. Anything
//! else (a new or missing name, a changed rule file, a replaced symlink, a signature too recent to
//! trust) gives up on the warm state and does the full walk, which rebuilds it.
//!
//! "Racy" timestamps (the problem git solves with its racy-git rule): a file or directory modified
//! within [`RACY_NS`] of the moment it was looked at may be modified again within the same clock tick
//! with identical size and times, so the signature cannot prove it unchanged. Such files are read again
//! on the next scan, and a directory that recent is not remembered at all.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use jig_fs::{DirStat, FileKind, Stat, lstat};
use jig_types::{Entry, Hash, Manifest, RelPath};

use crate::generated::LISTS;

/// A signature younger than this (nanoseconds) cannot prove a file or directory unchanged.
pub(crate) const RACY_NS: i64 = 50_000_000;

/// The shortest run of files of one directory for which the check holds it open.
const HOLD_FROM: usize = 3;

static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Forgets every warm state: call it whenever contents may have left a store (`gc`). A warm state
/// vouches that the contents of unchanged files are in the store without looking.
pub fn bump_epoch() {
    EPOCH.fetch_add(1, Ordering::SeqCst);
}

pub(crate) fn epoch() -> u64 {
    EPOCH.load(Ordering::SeqCst)
}

pub(crate) fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Whether the times of `st`, looked at at `now`, are too recent to prove it unchanged later.
pub(crate) fn is_racy(now: i64, st: &Stat) -> bool {
    now.saturating_sub(st.mtime_ns.max(st.ctime_ns)) < RACY_NS
}

/// Identity of a file as `stat` shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSig {
    mtime_ns: i64,
    ctime_ns: i64,
    ino: u64,
    size: u64,
}

impl FileSig {
    pub(crate) fn of(st: &Stat) -> FileSig {
        FileSig {
            mtime_ns: st.mtime_ns,
            ctime_ns: st.ctime_ns,
            ino: st.ino,
            size: st.size,
        }
    }
}

/// Identity of a directory (its size says nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirSig {
    mtime_ns: i64,
    ctime_ns: i64,
    ino: u64,
}

impl DirSig {
    pub(crate) fn of(st: &Stat) -> DirSig {
        DirSig {
            mtime_ns: st.mtime_ns,
            ctime_ns: st.ctime_ns,
            ino: st.ino,
        }
    }
}

/// One file or symlink of the last scan.
#[derive(Debug, Clone)]
pub(crate) struct WFile {
    pub(crate) rel: RelPath,
    pub(crate) sig: FileSig,
    pub(crate) symlink: bool,
    /// Its times were too recent to trust: read it again next time.
    pub(crate) racy: bool,
    pub(crate) entry: Entry,
}

/// One walked directory.
#[derive(Debug, Clone)]
pub(crate) struct DirRec {
    pub(crate) rel: String,
    pub(crate) sig: DirSig,
    /// Its times were too recent to trust: list it again next time.
    pub(crate) racy: bool,
}

/// Everything the last full or warm scan of a folder saw.
#[derive(Debug, Clone)]
pub(crate) struct Warm {
    pub(crate) folder: PathBuf,
    pub(crate) store_dir: PathBuf,
    pub(crate) epoch: u64,
    /// Walked directories by path relative to the folder (`""` is the folder itself).
    pub(crate) dirs: Vec<DirRec>,
    /// Ignore-rule files that exist, by relative path.
    pub(crate) rules: Vec<(String, FileSig)>,
    /// The lists of [`crate::generated::LISTS`], as far as they existed.
    pub(crate) generated: ListSigs,
    pub(crate) files: Vec<WFile>,
    pub(crate) manifest: Arc<Manifest>,
    /// Hash of `manifest` once the caller has stored it.
    pub(crate) manifest_hash: Option<Hash>,
}

/// What a check of one file found.
pub(crate) enum Verdict {
    Same,
    /// A regular file whose signature changed (or that was racy): read it again.
    Changed(Stat),
    /// The file is gone, changed kind, or a symlink changed.
    Stale,
}

/// The paths a partial check looks at (see `StatCache::scan_only`).
pub(crate) struct Only<'a> {
    /// The paths asked for: each with everything below it.
    listed: HashSet<&'a str>,
    /// Every directory above one of them, the folder itself included.
    above: HashSet<&'a str>,
}

impl<'a> Only<'a> {
    pub(crate) fn new(paths: &'a [RelPath]) -> Only<'a> {
        let listed: HashSet<&str> = paths.iter().map(RelPath::as_str).collect();
        let mut above = HashSet::new();
        for path in &listed {
            let mut cur = *path;
            // Once one is there, so are those above it.
            while !cur.is_empty() {
                cur = parent_of(cur);
                if !above.insert(cur) {
                    break;
                }
            }
        }
        Only { listed, above }
    }

    /// Whether `rel` is one of the paths or is below one.
    fn inside(&self, rel: &str) -> bool {
        let mut cur = rel;
        while !cur.is_empty() {
            if self.listed.contains(cur) {
                return true;
            }
            cur = parent_of(cur);
        }
        false
    }

    fn wants(&self, rel: &str) -> bool {
        self.above.contains(rel) || self.inside(rel)
    }
}

/// The result of checking a warm state against the disk.
pub(crate) struct Checked {
    /// How many directories, rule files and files were `lstat`ed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) looked: usize,
    /// One verdict per remembered file.
    pub(crate) files: Vec<Verdict>,
    /// Indices into `dirs` of directories whose signature changed (or was racy): list them again.
    pub(crate) changed_dirs: Vec<usize>,
    /// Indices of directories that are gone or are not directories any more.
    pub(crate) missing_dirs: Vec<usize>,
}

/// Runs `f(0..n)` over a few threads and returns the results in order.
pub(crate) fn par_collect<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    par_collect_min(n, 128, f)
}

/// Like [`par_collect`], staying on the calling thread when `n < min`.
pub(crate) fn par_collect_min<T: Send>(
    n: usize,
    min: usize,
    f: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let threads = threads();
    if n < min || threads < 2 {
        return (0..n).map(f).collect();
    }
    let chunk = n.div_ceil(threads);
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .step_by(chunk)
            .map(|start| {
                s.spawn(move || (start..(start + chunk).min(n)).map(f).collect::<Vec<T>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    })
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8)
}

/// Runs `f` over blocks that cover `0..n`, shared out among a few threads as each gets free, and
/// returns what they pushed in the order of the blocks.
fn par_blocks<T: Send>(n: usize, f: impl Fn(Range<usize>, &mut Vec<T>) + Sync) -> Vec<T> {
    let threads = threads();
    if n < 128 || threads < 2 {
        let mut out = Vec::with_capacity(n);
        f(0..n, &mut out);
        return out;
    }
    // Several blocks per thread, so that a slow one does not leave the others idle.
    let block = (n / (threads * 8)).clamp(16, 512);
    let next = AtomicUsize::new(0);
    let (f, next) = (&f, &next);
    let mut done: Vec<(usize, Vec<T>)> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(move || {
                    let mut mine = Vec::new();
                    loop {
                        let start = next.fetch_add(block, Ordering::Relaxed);
                        if start >= n {
                            return mine;
                        }
                        let end = (start + block).min(n);
                        let mut out = Vec::with_capacity(end - start);
                        f(start..end, &mut out);
                        mine.push((start, out));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    done.sort_unstable_by_key(|(start, _)| *start);
    done.into_iter().flat_map(|(_, out)| out).collect()
}

pub(crate) fn join(folder: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        folder.to_path_buf()
    } else {
        folder.join(rel)
    }
}

/// The parent directory of a relative path (`""` for the folder itself).
pub(crate) fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

/// The signature of each list of [`LISTS`], `None` for one that does not exist.
pub(crate) type ListSigs = [Option<FileSig>; LISTS.len()];

pub(crate) fn generated_sig(folder: &Path) -> ListSigs {
    LISTS.map(|list| {
        lstat(&folder.join(".jig").join(list))
            .ok()
            .map(|st| FileSig::of(&st))
    })
}

enum DirVerdict {
    Same,
    Changed,
    Missing,
}

enum Item {
    /// A directory or a file a partial check did not look at.
    UnseenDir,
    UnseenFile,
    Dir(DirVerdict),
    Rule(bool),
    File(Verdict),
}

impl WFile {
    /// What `st`, the `lstat` of the file now (`None` if it failed), says about it.
    fn verdict(&self, st: Option<Stat>) -> Verdict {
        let Some(st) = st else {
            return Verdict::Stale;
        };
        let same = FileSig::of(&st) == self.sig;
        if self.symlink {
            if st.kind == FileKind::Symlink && same {
                Verdict::Same
            } else {
                Verdict::Stale
            }
        } else if st.kind != FileKind::File {
            Verdict::Stale
        } else if same && !self.racy {
            Verdict::Same
        } else {
            Verdict::Changed(st)
        }
    }
}

impl Warm {
    /// Whether the state describes this folder and store and no content can have left the store.
    pub(crate) fn applies_to(&self, folder: &Path, store_dir: &Path) -> bool {
        self.folder == folder && self.store_dir == store_dir && self.epoch == epoch()
    }

    /// Checks the warm state against the disk. `None` means "do the full walk": the identity, the
    /// generated list or an ignore-rule file changed (a rule can change what every directory holds).
    ///
    /// With `only`, the directories and files outside it are answered `Same` without being looked
    /// at, unless they are racy. What is remembered of them stays as it was, so a later whole
    /// check still sees every change. The rule files are always looked at.
    pub(crate) fn check(
        &self,
        folder: &Path,
        store_dir: &Path,
        only: Option<&Only<'_>>,
    ) -> Option<Checked> {
        if !self.applies_to(folder, store_dir) || generated_sig(folder) != self.generated {
            return None;
        }
        let nd = self.dirs.len();
        let nr = self.rules.len();
        let items = par_blocks(nd + nr + self.files.len(), |block, out| {
            // The directory of the run of files at hand, held open (one per thread).
            let mut held: Option<(&str, DirStat)> = None;
            let end = block.end;
            for i in block {
                if i < nd {
                    let d = &self.dirs[i];
                    if !d.racy && only.is_some_and(|o| !o.wants(&d.rel)) {
                        out.push(Item::UnseenDir);
                        continue;
                    }
                    out.push(Item::Dir(match lstat(&join(folder, &d.rel)) {
                        Ok(st) if st.kind == FileKind::Dir => {
                            if d.racy || DirSig::of(&st) != d.sig {
                                DirVerdict::Changed
                            } else {
                                DirVerdict::Same
                            }
                        }
                        _ => DirVerdict::Missing,
                    }));
                    continue;
                }
                if i < nd + nr {
                    let (rel, sig) = &self.rules[i - nd];
                    out.push(Item::Rule(lstat(&join(folder, rel)).is_ok_and(|st| {
                        st.kind == FileKind::File && FileSig::of(&st) == *sig
                    })));
                    continue;
                }
                let at = i - nd - nr;
                let f = &self.files[at];
                let rel = f.rel.as_str();
                if !f.racy && only.is_some_and(|o| !o.wants(rel)) {
                    out.push(Item::UnseenFile);
                    continue;
                }
                let parent = parent_of(rel);
                if held.as_ref().is_none_or(|(dir, _)| *dir != parent) {
                    // Opening and closing costs about two lookups: only for a run that repays it.
                    // A partial check looks at too few of them.
                    let run = only.is_none()
                        && i + HOLD_FROM <= end
                        && self
                            .files
                            .get(at + HOLD_FROM - 1)
                            .is_some_and(|last| parent_of(last.rel.as_str()) == parent);
                    held = run.then(|| (parent, DirStat::open(join(folder, parent))));
                }
                let st = match &held {
                    Some((_, dir)) if parent.is_empty() => dir.lstat(rel),
                    Some((_, dir)) => dir.lstat(&rel[parent.len() + 1..]),
                    None => lstat(&folder.join(rel)),
                };
                out.push(Item::File(f.verdict(st.ok())));
            }
        });
        let mut out = Checked {
            looked: items.len(),
            files: Vec::with_capacity(self.files.len()),
            changed_dirs: Vec::new(),
            missing_dirs: Vec::new(),
        };
        for (i, item) in items.into_iter().enumerate() {
            match item {
                Item::UnseenDir => out.looked -= 1,
                Item::UnseenFile => {
                    out.looked -= 1;
                    out.files.push(Verdict::Same);
                }
                Item::Dir(DirVerdict::Same) => {}
                Item::Dir(DirVerdict::Changed) => out.changed_dirs.push(i),
                Item::Dir(DirVerdict::Missing) => out.missing_dirs.push(i),
                Item::Rule(true) => {}
                Item::Rule(false) => return None,
                Item::File(v) => out.files.push(v),
            }
        }
        Some(out)
    }
}

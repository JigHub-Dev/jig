// lang:file

use jig_fs::os::OsStrExt;
use jig_types::tr;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use jig_fs::{FileKind, Names, Stat, lstat, set_mtime_ns, verify_names};
use jig_store::Store;
use jig_types::{Entry, EntryKind, Hash, JigError, Manifest, RelPath, Result};

use crate::rules::RuleSet;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// The files and directories [`flush`] was asked for, in this thread: a test cannot cut the power.
    pub(crate) static FLUSHED: std::cell::RefCell<Vec<(Vec<String>, Vec<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Puts what was just written on disk before answering: a power cut must not leave files of zeros,
/// which would be taken for the agent's edits. `files` were written; `touched` also holds what was
/// removed, whose directories are flushed too. One drive flush for the whole batch.
fn flush(folder: &Path, files: &[&RelPath], touched: &[&RelPath]) -> Result<()> {
    if touched.is_empty() {
        return Ok(());
    }
    let mut dirs = BTreeSet::new();
    for path in touched {
        let mut dir = path.parent();
        while let Some(d) = dir {
            dir = d.parent();
            dirs.insert(d.as_str().to_string());
        }
    }
    dirs.insert(String::new());
    #[cfg(test)]
    FLUSHED.with_borrow_mut(|f| {
        let mut names: Vec<String> = files.iter().map(|p| p.as_str().to_string()).collect();
        names.sort();
        f.push((names, dirs.iter().cloned().collect()));
    });
    let files: Vec<PathBuf> = files.iter().map(|p| p.to_fs_path(folder)).collect();
    let dirs: Vec<PathBuf> = dirs.iter().map(|d| folder.join(d)).collect();
    jig_fs::flush_batch(folder, &files, &dirs)?;
    Ok(())
}

/// How [`apply_with`] writes files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Give a written file the modification time stored with its content (false: the time of the
    /// write, which is what build tools expect when a source changes).
    pub preserve_mtime: bool,
    /// The folder is a project's: a rule file does not keep what is versioned from being written or
    /// removed (a local file in the way is dirty like any other). Versioned is what `from` holds, and
    /// what `to` holds although its own rule files ignore it. What only a local rule hides, the
    /// built-in names and what jig generated in the folder stay untouched.
    pub versioned: bool,
    /// A directory that holds nothing but directories gives way to a file or link of `to`. For a
    /// folder whose manifests leave out the person's empty directories.
    pub clear_empty_dirs: bool,
}

/// Whether there is nothing but directories below the directory `dir`; false if it cannot be read.
fn only_directories(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|e| {
            e.is_ok_and(|e| e.file_type().is_ok_and(|t| t.is_dir()) && only_directories(&e.path()))
        })
    })
}

/// Removes `dir` and the directories below it. It never removes anything else: the removal of one
/// that is not empty fails.
fn remove_directories(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        remove_directories(&entry?.path())?;
    }
    std::fs::remove_dir(dir)
}

/// Whether `path` is a directory that holds something other than directories, ignored or not.
pub fn is_occupied_dir(path: &Path) -> bool {
    lstat(path).is_ok_and(|st| st.kind == FileKind::Dir) && !only_directories(path)
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// Files and symlinks written (created or replaced).
    pub written: Vec<RelPath>,
    /// Files and symlinks removed.
    pub deleted: Vec<RelPath>,
    /// Directories removed because they were left empty.
    pub removed_dirs: Vec<RelPath>,
    /// Paths left alone because the disk did not match what `from` says (someone changed them).
    pub skipped_dirty: Vec<RelPath>,
    /// Paths left alone because the folder's ignore rules ignore them.
    pub skipped_ignored: Vec<RelPath>,
    /// Files written that the caller's own rules ignore (filled in by whoever knows those rules).
    pub ignored_tracked: Vec<RelPath>,
    /// Each file written, with its content and how the disk showed it right after (see
    /// [`crate::StatCache::seed`]).
    pub(crate) stamps: Vec<(RelPath, Hash, Stat)>,
}

/// State of an ancestor chain on disk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chain {
    /// Every ancestor exists and is a real directory.
    Dirs,
    /// Some ancestor does not exist (so nothing is below it).
    Missing,
    /// Some ancestor is a file or a symlink: nothing may be written through it.
    Blocked,
}

/// [`apply_with`] with the default options (written files get the time of the write).
pub fn apply(folder: &Path, from: &Manifest, to: &Manifest, store: &Store) -> Result<ApplyOutcome> {
    apply_with(folder, from, to, store, ApplyOptions::default())
}

/// The paths among `paths` that the folder's own rules (rule files and built-in names) ignore.
pub fn ignored_among<'a>(
    folder: &Path,
    paths: impl IntoIterator<Item = &'a RelPath>,
) -> Result<Vec<RelPath>> {
    let mut rules = RuleSet::new(folder);
    let mut ignored = Vec::new();
    for path in paths {
        if rules.is_ignored(path, false)? {
            ignored.push(path.clone());
        }
    }
    Ok(ignored)
}

/// Like [`ignored_among`], but only by the project's rule files: neither the built-in names nor what
/// jig generated in the folder count.
pub fn ignored_by_rule_files<'a>(
    folder: &Path,
    paths: impl IntoIterator<Item = &'a RelPath>,
) -> Result<Vec<RelPath>> {
    let mut rules = RuleSet::without_generated(folder);
    let mut ignored = Vec::new();
    for path in paths {
        if !path.components().any(crate::rules::is_builtin_ignored_name)
            && rules.is_ignored(path, false)?
        {
            ignored.push(path.clone());
        }
    }
    Ok(ignored)
}

/// Fails, naming both, when `to` holds two names that the disk of `folder` takes for one.
pub fn check_writable(folder: &Path, to: &Manifest) -> Result<()> {
    if cfg!(windows)
        && let Some((path, why)) = to
            .entries
            .keys()
            .find_map(|p| Some((p, jig_types::windows_name_problem(p.as_str())?)))
    {
        return Err(JigError::invalid(
            tr!(es: "{path}: {why}; esta versión no se puede escribir en Windows (cambia el nombre desde otro sistema)", en: "{path}: {why}; this version cannot be written on Windows (change the name from another system)"
            ),
        ));
    }
    let pairs = jig_types::same_key_pairs(to.entries.keys());
    match jig_fs::merged_by_disk(folder, pairs)? {
        Some((a, b)) => Err(jig_types::merged_on_disk(a, b)),
        None => Ok(()),
    }
}

/// Fails, naming it, when one of `paths` of `folder` cannot be replaced or removed now.
fn check_unblocked<'a>(folder: &Path, paths: impl Iterator<Item = &'a RelPath>) -> Result<()> {
    for path in paths {
        let Some(why) = jig_fs::blocked(&path.to_fs_path(folder))? else {
            continue;
        };
        let why = match why {
            jig_fs::Blocked::Held => {
                tr!(es: "otro programa lo tiene abierto (un editor o el antivirus): ciérralo", en: "another program has it open (an editor or the antivirus): close it")
            }
            jig_fs::Blocked::ReadOnly => {
                tr!(es: "es de solo lectura: quita ese atributo", en: "it is read-only: clear that attribute")
            }
        };
        return Err(JigError::invalid(
            tr!(es: "{path}: {why} y repite. No se escribió ningún archivo", en: "{path}: {why} and try again. No file was written"),
        ));
    }
    Ok(())
}

/// Writes into `folder` only what differs between `from` (what the folder holds) and `to`.
///
/// Files are written atomically (the blob is cloned to a temporary file in the destination directory,
/// mode set, then renamed). Parent directories are created, directories left empty by deletions are
/// removed, symlinks and the executable bit are restored. A path that exists on disk and does not
/// match `from` (or `to`, when it is already as wanted) is never destroyed: it is reported in
/// `skipped_dirty`. Paths ignored by the folder's rule files are never touched, unless
/// [`ApplyOptions::versioned`] says otherwise.
///
/// Racing writers: the disk is inspected, then the temporary file is prepared, and immediately before
/// the rename (or the removal) the path is inspected again; if it changed in between it is skipped as
/// dirty. What remains is the few microseconds between that last inspection and the `rename` system
/// call: POSIX has no compare-and-rename, so a program that writes exactly then can still be
/// overwritten. Folders are written only by their agent and `apply` runs under the folder's lock, so
/// this needs an agent that writes while it runs a jig command.
pub fn apply_with(
    folder: &Path,
    from: &Manifest,
    to: &Manifest,
    store: &Store,
    options: ApplyOptions,
) -> Result<ApplyOutcome> {
    if lstat(folder)?.kind != FileKind::Dir {
        return Err(
            JigError::invalid(format!("{} is not a directory", folder.display()))
                .server_path(folder),
        );
    }
    check_writable(folder, to)?;
    let deletes: Vec<(&RelPath, &Entry)> = from
        .entries
        .iter()
        .filter(|(p, _)| !to.entries.contains_key(*p))
        .collect();
    let writes: Vec<(&RelPath, &Entry)> = to
        .entries
        .iter()
        .filter(|(p, e)| from.entries.get(*p) != Some(*e))
        .collect();
    for (path, entry) in &writes {
        if entry.kind != EntryKind::Dir && !store.has_content(&entry.hash, entry.size) {
            return Err(JigError::not_found(format!(
                "content {} of {path} is not in the store",
                entry.hash
            )));
        }
    }

    let mut ctx = Ctx {
        folder,
        rules: RuleSet::new(folder),
        chains: HashMap::new(),
    };
    // Every rule file the loops below ask of is read now: one over its budget refuses the whole
    // apply before anything is written or removed.
    for (path, entry) in deletes.iter().chain(&writes) {
        ctx.rules.is_ignored(path, entry.kind == EntryKind::Dir)?;
    }
    // All or nothing where another program can hold a file: asked before the first write.
    check_unblocked(folder, deletes.iter().chain(&writes).map(|(p, _)| *p))?;
    let generated = (options.versioned).then(|| crate::generated::Generated::load(folder));
    let versioned = |path: &RelPath| {
        generated.as_ref().is_some_and(|g| {
            !g.covers(path.as_str())
                && !path.components().any(crate::rules::is_builtin_ignored_name)
        })
    };
    // Read only when a write would otherwise be skipped.
    let mut theirs: Option<crate::rules::TreeRules> = None;
    let mut out = ApplyOutcome::default();
    // A path the disk takes for another entry is in the way like any dirty one: what is there is not
    // what the manifest names, so it is neither removed nor written over.
    let mut names = Names::default();

    for (path, entry) in deletes {
        if !versioned(path) && ctx.rules.is_ignored(path, false)? {
            out.skipped_ignored.push(path.clone());
            continue;
        }
        match ctx.chain(path.parent().as_ref())? {
            Chain::Dirs => {}
            Chain::Missing => continue,
            Chain::Blocked => {
                out.skipped_dirty.push(path.clone());
                continue;
            }
        }
        if names.aliased(folder, path.as_str())?.is_some() {
            out.skipped_dirty.push(path.clone());
            continue;
        }
        let target = path.to_fs_path(folder);
        let seen = inspect(&target)?;
        if entry.kind == EntryKind::Dir {
            // An empty directory that is no longer wanted: removed only while it is still empty.
            if seen.is_some_and(|st| st.0.kind == FileKind::Dir)
                && std::fs::remove_dir(&target).is_ok()
            {
                out.removed_dirs.push(path.clone());
                ctx.chains.remove(path.as_str());
            }
            continue;
        }
        match &seen {
            None => {}
            Some(st) if matches_entry(&target, st, entry, &mut None)? => {
                if inspect(&target)? != seen {
                    out.skipped_dirty.push(path.clone());
                    continue;
                }
                jig_fs::remove_file(&target)?;
                out.deleted.push(path.clone());
            }
            Some(_) => out.skipped_dirty.push(path.clone()),
        }
    }

    for path in &out.deleted {
        let mut dir = path.parent();
        while let Some(d) = dir {
            if to.entries.get(&d).is_some_and(|e| e.kind == EntryKind::Dir)
                || ctx.rules.is_ignored(&d, true)?
                || std::fs::remove_dir(d.to_fs_path(folder)).is_err()
            {
                break;
            }
            ctx.chains.remove(d.as_str());
            out.removed_dirs.push(d.clone());
            dir = d.parent();
        }
    }
    out.removed_dirs.sort();
    out.removed_dirs.dedup();
    let mut names = Names::once_per_dir();

    for (path, entry) in writes {
        if ctx.rules.is_ignored(path, entry.kind == EntryKind::Dir)? {
            let mut tracked = versioned(path) && from.entries.contains_key(path);
            if !tracked && versioned(path) {
                let rules = match &mut theirs {
                    Some(rules) => rules,
                    None => theirs.insert(crate::rules::TreeRules::of_tree(to, |e| {
                        store.read(&e.hash)
                    })?),
                };
                tracked = rules.is_ignored(path);
            }
            if !tracked {
                out.skipped_ignored.push(path.clone());
                continue;
            }
        }
        let parent = path.parent();
        match ctx.chain(parent.as_ref())? {
            Chain::Blocked => {
                out.skipped_dirty.push(path.clone());
                continue;
            }
            Chain::Missing | Chain::Dirs => {}
        }
        // The parents first (each is looked at once); the name itself only if something is there.
        let aliased_parent = match &parent {
            Some(p) => names.aliased(folder, p.as_str())?.is_some(),
            None => false,
        };
        let target = path.to_fs_path(folder);
        let mut seen = match aliased_parent {
            true => None,
            false => inspect(&target)?,
        };
        if aliased_parent || (seen.is_some() && names.aliased(folder, path.as_str())?.is_some()) {
            out.skipped_dirty.push(path.clone());
            continue;
        }
        if entry.kind == EntryKind::Dir {
            match &seen {
                None => {
                    std::fs::create_dir_all(&target)?;
                    ctx.chains.insert(path.as_str().to_string(), Chain::Dirs);
                    out.written.push(path.clone());
                }
                Some(st) if st.0.kind == FileKind::Dir => {}
                Some(_) => out.skipped_dirty.push(path.clone()),
            }
            continue;
        }
        let mut cleared = false;
        if options.clear_empty_dirs
            && seen.as_ref().is_some_and(|st| st.0.kind == FileKind::Dir)
            && from
                .entries
                .get(path)
                .is_none_or(|e| e.kind == EntryKind::Dir)
            && only_directories(&target)
            && remove_directories(&target).is_ok()
        {
            cleared = true;
            seen = None;
            // What was remembered of the directories that were here no longer holds.
            ctx.chains.clear();
        }
        // The file is read once, however many of the two entries it is compared with. A write after
        // that read changes what `write_entry` inspects before the rename.
        let mut on_disk = None;
        if let Some(st) = &seen
            && matches_entry(&target, st, entry, &mut on_disk)?
        {
            continue;
        }
        let expected_present = match (from.entries.get(path), &seen) {
            (Some(old), Some(st)) => matches_entry(&target, st, old, &mut on_disk)?,
            (Some(_), None) => false,
            (None, seen) => seen.is_none(),
        } || cleared;
        if !expected_present {
            out.skipped_dirty.push(path.clone());
            continue;
        }
        if let Some(p) = &parent
            && ctx.chains.get(p.as_str()) != Some(&Chain::Dirs)
        {
            std::fs::create_dir_all(p.to_fs_path(folder))?;
            ctx.chains.insert(p.as_str().to_string(), Chain::Dirs);
        }
        if let Some(stamp) = write_entry(&target, entry, store, &seen, options)? {
            out.written.push(path.clone());
            if let Some(st) = stamp {
                out.stamps.push((path.clone(), entry.hash, st));
            }
        } else {
            out.skipped_dirty.push(path.clone());
        }
    }
    verify_names(folder, out.written.iter().map(RelPath::as_str))?;
    let files: Vec<&RelPath> = out
        .written
        .iter()
        .filter(|p| matches!(to.entries[*p].kind, EntryKind::File { .. }))
        .collect();
    let touched: Vec<&RelPath> = out
        .written
        .iter()
        .chain(&out.deleted)
        .chain(&out.removed_dirs)
        .collect();
    flush(folder, &files, &touched)?;
    Ok(out)
}

struct Ctx<'a> {
    folder: &'a Path,
    rules: RuleSet,
    chains: HashMap<String, Chain>,
}

impl Ctx<'_> {
    /// State of the directory chain from the folder root down to `dir` (None is the root itself).
    fn chain(&mut self, dir: Option<&RelPath>) -> Result<Chain> {
        let Some(dir) = dir else {
            return Ok(Chain::Dirs);
        };
        if let Some(c) = self.chains.get(dir.as_str()) {
            return Ok(*c);
        }
        let upper = self.chain(dir.parent().as_ref())?;
        let state = if upper != Chain::Dirs {
            upper
        } else {
            match lstat(&dir.to_fs_path(self.folder)) {
                Ok(st) if st.kind == FileKind::Dir => Chain::Dirs,
                Ok(_) => Chain::Blocked,
                Err(e) if e.kind() == io::ErrorKind::NotFound => Chain::Missing,
                Err(e) => return Err(e.into()),
            }
        };
        if state != Chain::Missing {
            self.chains.insert(dir.as_str().to_string(), state);
        }
        Ok(state)
    }
}

/// The state of `path` on disk, or `None` when nothing is there (never follows a final symlink).
pub(crate) fn inspect(path: &Path) -> Result<Option<Identity>> {
    match lstat(path) {
        Ok(st) => Ok(Some(Identity(st))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        // A path component is a file: something is in the way, and it is not what any manifest says.
        Err(e) if e.raw_os_error() == Some(20) => Ok(Some(Identity(Stat {
            kind: FileKind::Other,
            size: 0,
            mode: 0,
            executable: false,
            mtime_ns: 0,
            ctime_ns: 0,
            ino: 0,
            dev: 0,
        }))),
        Err(e) => Err(e.into()),
    }
}

/// What identifies a file on disk between two inspections.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Identity(Stat);

impl PartialEq for Identity {
    fn eq(&self, other: &Identity) -> bool {
        let (a, b) = (&self.0, &other.0);
        a.kind == b.kind
            && a.size == b.size
            && a.mtime_ns == b.mtime_ns
            && a.ctime_ns == b.ctime_ns
            && a.ino == b.ino
    }
}

/// Whether what is on disk at `path` (already inspected as `seen`) is `entry`. `hashed` keeps the
/// hash of the file at `path` once it was read, for the next question about the same file.
fn matches_entry(
    path: &Path,
    seen: &Identity,
    entry: &Entry,
    hashed: &mut Option<Hash>,
) -> Result<bool> {
    let st = &seen.0;
    Ok(match (entry.kind, st.kind) {
        (EntryKind::File { executable }, FileKind::File) => {
            // A plain entry (no exact mode recorded) only cares about the executable bit, as before.
            // A disk with no permission bits cannot differ in them.
            let same_mode = cfg!(windows)
                || match entry.mode {
                    Some(exact) => st.mode & 0o1777 == u32::from(exact) & 0o1777,
                    None => st.executable == executable,
                };
            st.size == entry.size
                && same_mode
                && match *hashed {
                    Some(held) => held,
                    None => *hashed.insert(hash_file(path)?),
                } == entry.hash
        }
        (EntryKind::Dir, FileKind::Dir) => true,
        (EntryKind::Symlink, FileKind::Symlink) => {
            Hash::of(jig_fs::os::read_link(path)?.as_os_str().as_bytes()) == entry.hash
        }
        _ => false,
    })
}

fn hash_file(path: &Path) -> Result<Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path)?)?;
    Ok(Hash(*hasher.finalize().as_bytes()))
}

/// Writes `entry` at `target` through a temporary file in the same directory and a rename.
///
/// Returns `None` (and writes nothing) when `target` is no longer as it was `seen` right before the
/// rename. For a file it wrote it also returns how the disk showed it after the rename, when that is
/// what was written.
pub(crate) fn write_entry(
    target: &Path,
    entry: &Entry,
    store: &Store,
    seen: &Option<Identity>,
    options: ApplyOptions,
) -> Result<Option<Option<Stat>>> {
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target.file_name().unwrap_or(OsStr::new("file"));
    let mut tmp_name = std::ffi::OsString::from(".");
    let name = name.to_string_lossy();
    let mut end = name.len().min(100);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    tmp_name.push(&name[..end]);
    tmp_name.push(format!(
        ".jig-tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp: PathBuf = dir.join(tmp_name);
    let result = (|| -> Result<Option<Option<Stat>>> {
        let mut written_at = None;
        match entry.kind {
            EntryKind::File { .. } => {
                // The mode and the time are set right below, once: the copy brings neither.
                let blob_mtime = (store.blobs().copy_content_to(&entry.hash, &tmp))
                    .map_err(|e| e.in_file(&target.display().to_string()).server_path(target))?;
                // Never set-user-ID or set-group-ID from a manifest.
                let mode = entry.file_mode().unwrap_or(0o644) & 0o1777;
                jig_fs::os::set_mode(&tmp, mode)?;
                let when = if options.preserve_mtime {
                    blob_mtime
                } else {
                    now_ns()
                };
                set_mtime_ns(&tmp, when)?;
                written_at = Some(when);
            }
            EntryKind::Symlink => {
                let bytes = store.read(&entry.hash)?;
                jig_fs::os::symlink(OsStr::from_bytes(&bytes), &tmp)?;
            }
            // Empty directories are created by `apply_with` itself, never through a temporary file.
            EntryKind::Dir => return Ok(None),
        }
        if inspect(target)? != *seen {
            return Ok(None);
        }
        jig_fs::rename(&tmp, target)?;
        // Anything that wrote over it since would show another time or size.
        let stamp = written_at.and_then(|when| {
            lstat(target).ok().filter(|st| {
                st.kind == FileKind::File && st.size == entry.size && st.mtime_ns == when
            })
        });
        Ok(Some(stamp))
    })();
    if !matches!(result, Ok(Some(_))) {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The current time in nanoseconds since the Unix epoch.
fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(all(test, windows))]
mod held_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn with_one_file_held_open_none_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let store = Store::create(home.path(), "p").unwrap();
        let tree = |text: &str| {
            let mut tree = Manifest::new();
            for name in ["a", "b"] {
                let entry = Entry {
                    kind: EntryKind::File { executable: false },
                    hash: store.put_bytes(text.as_bytes()).unwrap(),
                    size: text.len() as u64,
                    mode: None,
                };
                tree.entries.insert(RelPath::new(name).unwrap(), entry);
            }
            tree
        };
        let (old, new) = (tree("old"), tree("newer"));
        apply(tmp.path(), &Manifest::new(), &old, &store).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(tmp.path().join("b"))
            .unwrap();
        assert!(apply(tmp.path(), &old, &new, &store).is_err());
        assert_eq!(std::fs::read(tmp.path().join("a")).unwrap(), b"old");
        drop(held);
        apply(tmp.path(), &old, &new, &store).unwrap();
        assert_eq!(std::fs::read(tmp.path().join("b")).unwrap(), b"newer");
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    /// What an apply leaves on disk is the content of the manifest, byte for byte, with its mode and
    /// its time, whatever the way the bytes got there.
    #[test]
    fn written_files_have_the_content_the_mode_and_the_time_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let store = Store::create(home.path(), "p").unwrap();
        let cases: [(&str, &[u8], bool); 5] = [
            ("empty", b"", false),
            ("run.sh", b"#!/bin/sh\n", true),
            ("sub/no-newline", b"last", false),
            ("sub/crlf", b"a\r\nb\r\n", false),
            ("sub/big", &[7u8; 300_000], false),
        ];
        let mut to = Manifest::new();
        for (name, bytes, executable) in cases {
            let entry = Entry {
                kind: EntryKind::File { executable },
                hash: store.put_bytes(bytes).unwrap(),
                size: bytes.len() as u64,
                mode: None,
            };
            to.entries.insert(RelPath::new(name).unwrap(), entry);
        }
        for preserve_mtime in [false, true] {
            let folder = tmp.path().join(format!("folder-{preserve_mtime}"));
            std::fs::create_dir(&folder).unwrap();
            let before = now_ns();
            let options = ApplyOptions {
                preserve_mtime,
                ..Default::default()
            };
            let out = apply_with(&folder, &Manifest::new(), &to, &store, options).unwrap();
            assert_eq!(out.written.len(), cases.len());
            for (name, bytes, executable) in cases {
                let path = folder.join(name);
                assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
                let st = lstat(&path).unwrap();
                assert_eq!(st.executable, executable, "{name}");
                if cfg!(unix) {
                    let mode = if executable { 0o755 } else { 0o644 };
                    assert_eq!(st.mode, mode, "{name}");
                }
                let hash = Hash::of(bytes);
                if preserve_mtime {
                    let stored = lstat(&store.get_path(&hash)).unwrap().mtime_ns;
                    // Another apply of the same content may have touched the blob since.
                    assert!(st.mtime_ns <= stored, "{name}");
                } else {
                    // The clock of a file system may lag the process's by a tick.
                    assert!(st.mtime_ns >= before - 1_000_000_000, "{name}");
                }
            }
        }
    }

    #[test]
    fn a_file_compared_with_two_entries_answers_for_both() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        std::fs::write(&path, "new").unwrap();
        let entry = |content: &str| Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(content.as_bytes()),
            size: content.len() as u64,
            mode: None,
        };
        let seen = inspect(&path).unwrap().unwrap();
        let mut hashed = None;
        assert!(!matches_entry(&path, &seen, &entry("old"), &mut hashed).unwrap());
        assert_eq!(hashed, Some(Hash::of(b"new")));
        assert!(matches_entry(&path, &seen, &entry("new"), &mut hashed).unwrap());
    }
}

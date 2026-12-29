//! Consistent backups of a jig home, taken while the server runs, and verified restores.
//!
//! Why this is possible without stopping `jigd`: the trunk log is append-only and every blob is
//! immutable. A backup therefore only has to *pin* a point of the log (the end of its last complete,
//! valid frame, read without the server's lock) and copy the log up to there; every blob the pinned
//! records name already exists when they are pinned (a blob is published before the record that
//! uses it), and blobs are never rewritten, so copying them afterwards, in any order, while new ones
//! keep arriving, gives a superset of what the pinned trunk needs. The backup then proves that: every
//! manifest and every content of every pinned record is in the copy with the right size.
//!
//! Layout of a backup (a directory `jig-backup-<UTC time>` inside the destination you give):
//!
//! ```text
//! MANIFEST.json                 what was backed up: per project the tip, log length and CRC-32
//! projects/<name>/project.json  as in the home
//! projects/<name>/server.json
//! projects/<name>/origin.json  only a project copied from another one (P6)
//! projects/<name>/log/trunk.log the log, cut at the pinned length
//! projects/<name>/blobs/        every blob, loose or in packs, cloned when the volume can
//! projects/<name>/{receipts,verify,dossier,repair,folders}/   small state, copied before the pin
//! resolvers/                    home-level configuration, when there is one
//! export-scan/                  the content rules of exports, when there are any
//! CHECKED.json                  what was verified, so the next backup here does not read it again
//! projects/.runners/            revoked runners (denied), what the others may run (seen.json) and
//!                               the records org.log and allow.log; never the exceptions, allow.json
//! ```
//!
//! Not saved because the server rebuilds it: the search index, the Git mirrors, the stat caches, the
//! request ledger, the activity log and the board's token.
//!
//! A restore ([`restore`]) checks the whole backup first (every record by its CRC and id chain, every
//! blob by its BLAKE3 hash, the closure of the trunk), writes into a staging directory next to the new
//! home and renames it into place only when it opens cleanly. It never writes over an existing home
//! (one that holds nothing but the list of revoked runners counts as new, and it is kept).
//! A restore never un-revokes a runner it can see: its list is the union of the backup's, the target's,
//! that of a restore cut short (`.<home>.replaced-*`) and that of the home the backup was taken from,
//! or of the one given instead ([`RestoreOptions::revoked_from`]).

// lang:file

use jig_fs::os::{FileExt, OpenOptionsExt};
use jig_types::tr;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jig_types::{ChangeOp, Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, TxRecord};
use serde::{Deserialize, Serialize};

use crate::copy::{Seen, Trees, in_threads, long_way};
use crate::manifests::{self, Parsed, Source, loose_header};
#[path = "backup_unfinished.rs"]
mod unfinished;
pub use unfinished::check_unfinished_restore;
#[path = "backup_checked.rs"]
mod checked;

use crate::delta;
use crate::pack::{Cache, PackSet, read_in};
use crate::runners::record_files;
use crate::{
    FORMAT_VERSION, FORMAT_VERSION_PACKS, FORMAT_VERSION_TRUNKS, FORMAT_VERSION_ZSTD, ProjectInfo,
    Store, list_projects, log, now_ms, project_dir, read_revoked, revoked_file, write_revoked,
};

type Result<T> = std::result::Result<T, JigError>;

/// Prefix of the directory name of every backup.
pub const BACKUP_PREFIX: &str = "jig-backup-";
/// The file that marks a backup as complete and says what is in it.
pub const MANIFEST_NAME: &str = "MANIFEST.json";
/// Version of the backup layout.
pub const BACKUP_FORMAT: u32 = 1;

/// Small state directories of a project, copied as they are.
const STATE_DIRS: [&str; 6] = [
    "receipts", "verify", "dossier", "repair", "markers", "folders",
];
/// Files of a project copied as they are.
const STATE_FILES: [&str; 6] = [
    "project.json",
    "server.json",
    // Freeze windows (`jigd`): a restored project is still frozen.
    "freezes.json",
    crate::SERVER_EXEC_FILE,
    crate::ORIGIN_FILE,
    // The link of a project that receives `jig push` (`jigd`).
    "pushed_from.json",
];
/// Directories of the home (outside `projects/`) that are configuration and are saved.
const HOME_DIRS: [&str; 2] = ["resolvers", "export-scan"];
/// How many times the copy of the blobs is completed when the closure check finds something missing
/// (a `gc` or a repack of the live store moved a blob between the listing and the copy).
const CLOSURE_ATTEMPTS: usize = 4;
/// Longest list of problems kept in a report.
const MAX_PROBLEMS: usize = 40;
/// A partial backup older than this is removed by the next backup.
const STALE_PARTIAL: Duration = Duration::from_secs(24 * 3600);
/// Name of the lock file inside the destination.
const LOCK_NAME: &str = ".jig-backup.lock";

/// What one extra trunk of a project contributed to a backup (P1): its log pinned like the first one's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrunkBackup {
    /// Trunk name.
    pub name: String,
    /// The pinned tip of the trunk.
    pub tip: u64,
    /// Length of the copied log in bytes.
    pub log_len: u64,
    /// CRC-32 of the whole copied log.
    pub log_crc32: u32,
    /// Hash of the manifest of the tip.
    pub tip_manifest: String,
}

/// What one project contributed to a backup (and what a restore must give back).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectBackup {
    /// Project name.
    pub name: String,
    /// The pinned tip of the trunk.
    pub tip: u64,
    /// Length of the copied log in bytes.
    pub log_len: u64,
    /// CRC-32 of the whole copied log.
    pub log_crc32: u32,
    /// Hash of the manifest of the tip (all zeros for an empty project).
    pub tip_manifest: String,
    /// Blobs copied (loose files plus the objects of the packs).
    pub blobs: u64,
    /// Bytes of those blobs.
    pub blob_bytes: u64,
    /// The extra trunks of the project (P1), each with its own pinned log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trunks: Vec<TrunkBackup>,
}

/// `MANIFEST.json`: written last, so a backup that has it is complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    /// [`BACKUP_FORMAT`].
    pub format: u32,
    /// When the backup started, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
    /// The home it was taken from.
    pub source_home: String,
    /// The version of the tool that wrote it.
    pub tool: String,
    /// One entry per project.
    pub projects: Vec<ProjectBackup>,
    /// Home-level directories saved.
    #[serde(default)]
    pub home_dirs: Vec<String>,
}

/// Options of [`backup`].
#[derive(Debug, Clone, Default)]
pub struct BackupOptions {
    /// Only these projects; empty means all.
    pub projects: Vec<String>,
    /// Skip hashing every blob of the finished backup (the closure check always runs).
    pub quick: bool,
    /// Keep only this many backups in the destination (the new one included).
    pub keep: Option<usize>,
    /// Read every blob again, whatever the last backup here noted as verified.
    pub full: bool,
}

/// How far a running backup is, for whoever wants to say so (see [`backup_with_progress`]).
#[derive(Debug, Default)]
pub struct BackupProgress {
    /// Loose blobs and pack files copied or cloned so far.
    pub files: AtomicU64,
    /// Manifests the closure check has to read.
    pub manifests: AtomicU64,
    /// Manifests it has read.
    pub manifests_checked: AtomicU64,
}

/// What a backup of the project in `project` will copy from `blobs/`: `(files, bytes)`. Only a walk
/// with one `stat` per file, nothing is read.
pub fn blob_files(project: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    let blobs = project.join("blobs");
    count_blobs(&blobs, &mut files, &mut bytes);
    for entry in fs::read_dir(blobs.join("packs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(m) = entry.metadata()
            && m.is_file()
            && !entry.file_name().to_string_lossy().starts_with('.')
        {
            files += 1;
            bytes += m.len();
        }
    }
    (files, bytes)
}

/// What [`backup`] did.
#[derive(Debug, Clone)]
pub struct BackupReport {
    /// The directory of the new backup.
    pub dir: PathBuf,
    /// Its manifest.
    pub manifest: BackupManifest,
    /// Files made by cloning (no data written).
    pub cloned: u64,
    /// Files whose bytes were copied.
    pub copied: u64,
    /// Bytes in the files copied or cloned.
    pub bytes: u64,
    /// Time of the copy.
    pub copy_ms: u64,
    /// Time of the verification of the finished backup.
    pub verify_ms: u64,
    /// Blobs hashed by the verification.
    pub hashed: u64,
    /// Blobs not read again: verified by an earlier backup and unchanged since.
    pub reused: u64,
    /// Names of the old backups removed by the retention.
    pub removed: Vec<String>,
}

/// The outcome of checking a backup.
#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    /// What was checked, per project.
    pub projects: Vec<ProjectVerify>,
    /// Everything wrong that was found (at most [`MAX_PROBLEMS`], the real count in `problem_count`).
    pub problems: Vec<String>,
    /// How many problems there were in all.
    pub problem_count: usize,
    /// Blobs read and hashed.
    pub hashed: u64,
    /// Bytes hashed.
    pub hashed_bytes: u64,
    /// Blobs left unread because an earlier backup verified them (only while taking a backup).
    pub reused: u64,
}

/// What was checked for one project.
#[derive(Debug, Clone)]
pub struct ProjectVerify {
    /// Project name.
    pub name: String,
    /// Records read.
    pub records: u64,
    /// Distinct contents the trunk needs, all present.
    pub contents: u64,
}

impl VerifyReport {
    /// Whether nothing is wrong.
    pub fn ok(&self) -> bool {
        self.problem_count == 0
    }

    fn problem(&mut self, text: String) {
        self.problem_count += 1;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(text);
        }
    }

    /// `Ok` when nothing is wrong, else a `Corrupt` error listing the first problems.
    pub fn into_result(self) -> Result<VerifyReport> {
        if self.ok() {
            return Ok(self);
        }
        let more = self.problem_count - self.problems.len();
        let mut message = tr!(es: "{} problema(s) en el respaldo: {}", en: "{} problem(s) in the backup: {}",
            self.problem_count,
            self.problems.join("; ")
        );
        if more > 0 {
            message.push_str(&tr!(es: "; y {more} más", en: "; and {more} more"));
        }
        Err(JigError::corrupt(message).with_details(serde_json::json!({
            "problems": self.problems,
            "problem_count": self.problem_count,
        })))
    }
}

/// Options of [`restore`].
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    /// Only these projects; empty means all.
    pub projects: Vec<String>,
    /// Restore the folder cards (`folders/`: which work folder each agent holds, with its photos).
    pub folders: bool,
    /// Write `server_exec: true` in the restored projects whose backup has no value (one from
    /// before it existed). Without it they stay off; a value the backup has is kept either way.
    pub server_exec: bool,
    /// Where else the home the backup came from is, to take its revocations from.
    pub revoked_from: Option<PathBuf>,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        RestoreOptions {
            projects: Vec::new(),
            folders: true,
            server_exec: false,
            revoked_from: None,
        }
    }
}

/// The revocations a [`restore`] put in the new home.
#[derive(Debug, Clone)]
pub struct RestoredRevocations {
    /// The home consulted for later ones: the one the backup came from, or the one given instead.
    pub source: PathBuf,
    /// Whether it had a list.
    pub found: bool,
    /// Entries of that list.
    pub from_source: usize,
    /// Entries of the restored list, from every place together.
    pub merged: usize,
    /// The home the backup came from, when another was given and its list could not be read.
    pub unread: Option<PathBuf>,
}

/// What [`restore`] did.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    /// The new home.
    pub home: PathBuf,
    /// What each restored project gave back (tip, blobs).
    pub projects: Vec<ProjectBackup>,
    /// Time of the verification of the backup.
    pub verify_ms: u64,
    /// Time of the copy into the new home.
    pub copy_ms: u64,
    /// Blobs hashed.
    pub hashed: u64,
    /// Files cloned.
    pub cloned: u64,
    /// Files copied.
    pub copied: u64,
    /// What an earlier restore cut short had left beside the home, now taken in and removed.
    pub resumed: Vec<PathBuf>,
    /// The revoked runners of the new home.
    pub revocations: RestoredRevocations,
}

// ------------------------------------------------------------------------------------------------
// Reading blobs: loose files and packs.
// ------------------------------------------------------------------------------------------------

/// Read access to the blobs of a backup or of a restored project, without opening a `BlobStore` (that
/// creates directories: a backup may sit on a read-only volume).
///
/// A blob is a loose file `ab/<rest>` or an object of a pack in `packs/` (`jig gc --repack`; the
/// packs and their indexes are the ones `jig-store` itself reads). Load it after the files are copied.
struct BlobView {
    root: PathBuf,
    packs: PackSet,
    cache: Mutex<Cache>,
    /// Manifests already rebuilt: the next in the log is one record from the one before.
    parsed: Parsed,
}

impl BlobView {
    fn open(root: &Path) -> BlobView {
        BlobView {
            root: root.to_path_buf(),
            packs: PackSet::load(&root.join("packs"), None),
            cache: Mutex::new(Cache::new(48 << 20)),
            parsed: Parsed::new(64 << 20),
        }
    }

    fn source<'a>(&'a self, sets: &'a [&'a PackSet]) -> Source<'a> {
        Source {
            root: &self.root,
            sets,
            cache: &self.cache,
        }
    }

    fn path(&self, hash: &Hash) -> PathBuf {
        let hex = hash.to_hex();
        self.root.join(&hex[..2]).join(&hex[2..])
    }

    fn has_content(&self, hash: &Hash, size: u64) -> bool {
        match fs::symlink_metadata(self.path(hash)) {
            Ok(m) => m.is_file() && m.len() == size,
            Err(_) => match loose_header(&self.root, hash) {
                Some(header) => header.size == size,
                None => matches!(self.packs.find(hash), Ok(Some((_, e))) if e.size == size),
            },
        }
    }

    fn has(&self, hash: &Hash) -> bool {
        fs::symlink_metadata(self.path(hash)).is_ok()
            || loose_header(&self.root, hash).is_some()
            || matches!(self.packs.find(hash), Ok(Some(_)))
    }

    fn read_verified(&self, hash: &Hash) -> Result<Vec<u8>> {
        let bytes = match fs::read(self.path(hash)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some((_, bytes)) = self.manifest(hash)? {
                    return Ok(bytes);
                }
                read_in(&self.packs, &self.cache, hash)?
                    .ok_or_else(|| JigError::not_found(format!("blob {hash} is missing")))?
            }
            Err(e) => return Err(e.into()),
        };
        if Hash::of(&bytes) != *hash {
            return Err(JigError::corrupt(format!(
                "blob {hash} does not match its hash"
            )));
        }
        Ok(bytes)
    }

    /// The tree and JSON of a manifest kept as a record, checked against its hash, and kept for
    /// the ones that rest on it.
    fn manifest(&self, hash: &Hash) -> Result<Option<(Arc<Manifest>, Vec<u8>)>> {
        let Some((tree, bytes)) = self.source(&[&self.packs]).rebuild(hash, &[&self.parsed])?
        else {
            return Ok(None);
        };
        #[cfg(test)]
        REBUILT.with(|n| n.set(n.get() + 1));
        let project = self.root.parent().unwrap_or(&self.root);
        let tree = Arc::new(tree);
        self.parsed.insert(
            (project.to_path_buf(), *hash),
            Arc::clone(&tree),
            crate::manifest_weight(&tree),
        );
        Ok(Some((tree, bytes)))
    }
}

#[cfg(test)]
thread_local! {
    /// Manifests rebuilt from their records on this thread.
    static REBUILT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What [`REBUILT`] counts on this thread.
fn rebuilt_here() -> u64 {
    #[cfg(test)]
    return REBUILT.with(std::cell::Cell::get);
    #[cfg(not(test))]
    0
}

fn count_rebuilt(more: u64) {
    #[cfg(test)]
    REBUILT.with(|n| n.set(n.get() + more));
    #[cfg(not(test))]
    let _ = more;
}

/// The manifests rebuilt from their records, or read from a pack, and found to be what their name
/// says, with the length of each: the verification of a backup just built does not do it again.
type Proven = HashMap<Hash, u64>;

// ------------------------------------------------------------------------------------------------
// Copying files.
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Counts {
    cloned: u64,
    copied: u64,
    bytes: u64,
    vanished: u64,
    /// Files whose data was written (not cloned): flushed before the backup is published.
    to_sync: Vec<PathBuf>,
    progress: Option<Arc<BackupProgress>>,
    /// Whether the files copied through this are the ones `progress` counts (the blobs).
    counted: bool,
    /// Directories cloned by one call each.
    whole_dirs: u64,
}

impl Counts {
    /// Adds the files another [`Counts`] copied; its `whole_dirs` are not carried.
    fn add(&mut self, other: Counts) {
        self.cloned += other.cloned;
        self.copied += other.copied;
        self.bytes += other.bytes;
        self.vanished += other.vanished;
        self.to_sync.extend(other.to_sync);
    }
}

fn is_not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// Copies the regular files under `src` into `dst`, skipping dot-names (temporaries, staging) and
/// anything that vanishes while it is being read. With `only_missing`, files already in `dst` are
/// left alone (blobs are immutable, so a second pass only has to add what the first one missed).
fn copy_tree(src: &Path, dst: &Path, only_missing: bool, c: &mut Counts) -> Result<()> {
    let mut files = Vec::new();
    walk_tree(src, dst, &mut files, c)?;
    // One file does not depend on another: a few threads copy them.
    let (progress, counted) = (c.progress.clone(), c.counted);
    let done = in_threads(&files, |files, part: &mut Counts| {
        part.progress.clone_from(&progress);
        part.counted = counted;
        for (from, to) in files {
            copy_one(from, to, only_missing, part)?;
        }
        Ok(())
    })?;
    for part in done {
        c.add(part);
    }
    Ok(())
}

/// Makes under `dst` the folders of `src` and lists in `files` what [`copy_tree`] has to copy.
fn walk_tree(
    src: &Path,
    dst: &Path,
    files: &mut Vec<(PathBuf, PathBuf)>,
    c: &mut Counts,
) -> Result<()> {
    let rd = match fs::read_dir(src) {
        Ok(rd) => rd,
        Err(e) if is_not_found(&e) => {
            c.vanished += 1;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) if is_not_found(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(e) if is_not_found(&e) => {
                c.vanished += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if file_type.is_dir() {
            walk_tree(&from, &to, files, c)?;
        } else if file_type.is_file() {
            files.push((from, to));
        }
    }
    Ok(())
}

/// Clones `src` into `dst` with one call, where the system and the volume can: the blobs of a long
/// history are tens of thousands of files and a few hundred directories. `false` when nothing was
/// made, so the files go one by one.
fn clone_whole(src: &Path, dst: &Path, c: &mut Counts) -> Result<bool> {
    // Elsewhere there is no such call, and a copy made that way would not be flushed.
    if !cfg!(target_os = "macos") || jig_fs::clone_dir(src, dst).is_err() {
        return Ok(false);
    }
    c.whole_dirs += 1;
    account(dst, c)?;
    Ok(true)
}

/// Counts what a cloned directory holds, leaving out of it what [`copy_tree`] leaves out.
fn account(dir: &Path, c: &mut Counts) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let (path, kind) = (entry.path(), entry.file_type()?);
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if kind.is_dir() && !hidden {
            account(&path, c)?;
        } else if kind.is_dir() {
            fs::remove_dir_all(&path)?;
        } else if hidden || !kind.is_file() {
            fs::remove_file(&path)?;
        } else {
            c.bytes += entry.metadata()?.len();
            c.cloned += 1;
            if let Some(p) = c.progress.as_ref().filter(|_| c.counted) {
                p.files.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    Ok(())
}

/// Copies one regular file (cloning when it can); one that vanished is counted, not an error.
fn copy_one(from: &Path, to: &Path, only_missing: bool, c: &mut Counts) -> Result<()> {
    if only_missing && fs::symlink_metadata(to).is_ok() {
        return Ok(());
    }
    match jig_fs::clone_or_copy_file(from, to) {
        Ok(cloned) => {
            c.bytes += fs::metadata(to).map_or(0, |m| m.len());
            if cloned {
                c.cloned += 1;
            } else {
                c.copied += 1;
                c.to_sync.push(to.to_path_buf());
            }
            if let Some(p) = c.progress.as_ref().filter(|_| c.counted) {
                p.files.fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(e) if is_not_found(&e) => c.vanished += 1,
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Copies `blobs/`: the loose blobs, then the packs, each pack before its index (the index is what
/// makes a pack exist, so a copy that sees an index always has its pack).
fn copy_blobs(src: &Path, dst: &Path, only_missing: bool, c: &mut Counts) -> Result<()> {
    let rd = match fs::read_dir(src) {
        Ok(rd) => rd,
        Err(e) if is_not_found(&e) => {
            c.vanished += 1;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "packs" || !entry.path().is_dir() {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        if !only_missing {
            if !dst.exists() {
                fs::create_dir_all(dst)?;
            }
            // The records are a folder of folders: one call for each of those, so that none
            // holds the folder of the live store for long.
            if name == manifests::DIR {
                for shard in fs::read_dir(&from)?.flatten() {
                    let inner = shard.file_name();
                    if inner.to_string_lossy().starts_with('.') || !shard.path().is_dir() {
                        continue;
                    }
                    if !to.exists() {
                        fs::create_dir_all(&to)?;
                    }
                    let (from, to) = (shard.path(), to.join(&inner));
                    if !clone_whole(&from, &to, c)? {
                        copy_tree(&from, &to, false, c)?;
                    }
                }
                continue;
            }
            if clone_whole(&from, &to, c)? {
                continue;
            }
        }
        copy_tree(&from, &to, only_missing, c)?;
    }
    let (src_packs, dst_packs) = (src.join("packs"), dst.join("packs"));
    let names: Vec<String> = fs::read_dir(&src_packs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    if !dst_packs.exists() {
        fs::create_dir_all(&dst_packs)?;
    }
    for ext in [".pack", ".idx"] {
        for name in names.iter().filter(|n| n.ends_with(ext)) {
            copy_one(
                &src_packs.join(name),
                &dst_packs.join(name),
                only_missing,
                c,
            )?;
        }
    }
    Ok(())
}

/// A record written after the log was pinned can reach the copy while the manifest it is kept
/// against, older than it, was listed before it existed. Copies those too: every record of a backup
/// must rebuild, the ones no pinned record names included.
fn complete_bases(src: &Path, dst: &Path, c: &mut Counts) -> Result<()> {
    let mut view = BlobView::open(dst);
    let mut next: Vec<Hash> = manifests::list_records_in(dst, &|| {})
        .into_iter()
        .map(|(hash, ..)| hash)
        .collect();
    // Of what the packs hold, only the records have a base to complete.
    for found in view.packs.walk() {
        let (hash, ..) = found?;
        if view.packs.manifest_record(&hash)?.is_some() {
            next.push(hash);
        }
    }
    let mut seen = HashSet::new();
    while let Some(hash) = next.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let record = match fs::read(manifests::record_path(dst, &hash)) {
            Ok(record) => record,
            Err(e) if is_not_found(&e) => match view.packs.manifest_record(&hash)? {
                Some(record) => record,
                None => continue,
            },
            Err(e) => return Err(e.into()),
        };
        let Some(base) = crate::mlist::header(&record)?.base else {
            continue;
        };
        if !view.has(&base) {
            let hex = base.to_hex();
            let plain = Path::new(&hex[..2]).join(&hex[2..]);
            for relative in [plain, manifests::record_path(Path::new(""), &base)] {
                let (from, to) = (src.join(&relative), dst.join(&relative));
                if !from.is_file() {
                    continue;
                }
                if let Some(dir) = to.parent().filter(|d| !d.exists()) {
                    fs::create_dir_all(dir)?;
                }
                copy_one(&from, &to, true, c)?;
            }
        }
        if !view.has(&base) {
            // It went into a pack meanwhile.
            copy_blobs(src, dst, true, c)?;
            view = BlobView::open(dst);
        }
        next.push(base);
    }
    Ok(())
}

/// Copies `src` to `dst` (a single small file); `false` when the source does not exist.
fn copy_file_if_exists(src: &Path, dst: &Path, c: &mut Counts) -> Result<bool> {
    match jig_fs::clone_or_copy_file(src, dst) {
        Ok(cloned) => {
            c.bytes += fs::metadata(dst).map_or(0, |m| m.len());
            if cloned {
                c.cloned += 1;
            } else {
                c.copied += 1;
                c.to_sync.push(dst.to_path_buf());
            }
            Ok(true)
        }
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Copies what `home` remembers and records of its runners, when it has any.
fn copy_runner_records(home: &Path, into: &Path, c: &mut Counts) -> Result<()> {
    for (src, dst) in record_files(home).into_iter().zip(record_files(into)) {
        if let Some(dir) = dst.parent().filter(|_| src.is_file()) {
            fs::create_dir_all(dir)?;
            copy_file_if_exists(&src, &dst, c)?;
        }
    }
    Ok(())
}

/// The list of `home`, `None` when it has none. Fails when that cannot be told or it cannot be read.
fn list_of(home: &Path) -> Result<Option<BTreeSet<String>>> {
    let file = revoked_file(home);
    match file.try_exists() {
        Ok(false) => Ok(None),
        Ok(true) => read_revoked(home).map(Some),
        Err(e) => Err(JigError::new(
            ErrorCode::Io,
            tr!(es: "no se puede leer {}: {e}", en: "cannot read {}: {e}", file.display()),
        )
        .server_path(&file)),
    }
}

/// The revocations of the home the backup came from, or of `given` instead. Without `given`, a source
/// that cannot be read stops the restore.
fn source_revocations(
    source_home: &Path,
    given: Option<&Path>,
) -> Result<(BTreeSet<String>, RestoredRevocations)> {
    let mut unread = None;
    let mut extra = BTreeSet::new();
    let (source, list) = match given {
        Some(from) => {
            if !from.is_dir() {
                return Err(JigError::not_found(tr!(es: "--revoked-from {}: no es una carpeta", en: "--revoked-from {}: not a folder",
                    from.display()
                ))
                .server_path(from));
            }
            // The original still counts when it can be read.
            match list_of(source_home) {
                Ok(list) => extra.extend(list.into_iter().flatten()),
                Err(_) => unread = Some(source_home.to_path_buf()),
            }
            (from, list_of(from)?)
        }
        None => {
            let list =
                list_of(source_home).map_err(|e| {
                    JigError::new(
                    e.code,
                    tr!(es: "el hogar de donde salió el respaldo, {}, puede tener revocaciones que el \
                         respaldo no tiene: {}. Arréglalo o pasa ese hogar, o una copia, con \
                         `--revoked-from <hogar>`", en: "the home the backup came from, {}, may hold revocations that the \
                         backup does not have: {}. Fix it, or pass that home or a copy of it with \
                         `--revoked-from <home>`",
                        source_home.display(),
                        e.message
                    ),
                ).with_server_paths(&e).server_path(source_home)
                })?;
            (source_home, list)
        }
    };
    let found = list.is_some();
    let list = list.unwrap_or_default();
    let report = RestoredRevocations {
        source: source.to_path_buf(),
        found,
        from_source: list.len(),
        merged: 0,
        unread,
    };
    extra.extend(list);
    Ok((extra, report))
}

/// Removes the list of `home` and the directories that leaves empty; anything else keeps them.
fn drop_revocations(home: &Path) {
    let list = revoked_file(home);
    let _ = fs::remove_file(&list);
    if let Some(dir) = list.parent() {
        let _ = fs::remove_dir(dir);
    }
    let _ = fs::remove_dir(home.join("projects"));
    let _ = fs::remove_dir(home);
}

/// Whether `dir` holds nothing but the list of revoked runners (or nothing at all).
fn only_revocations(home: &Path, dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let (path, kind) = (entry.path(), entry.file_type()?);
        let list = revoked_file(home);
        let allowed = if kind.is_dir() {
            list.starts_with(&path) && only_revocations(home, &path)?
        } else {
            kind.is_file() && path == list
        };
        if !allowed {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Puts `staging` where `new_home` is. A `new_home` with a list of revocations (already merged into
/// `staging`) is set aside first and put back if the rename fails.
fn publish(staging: &Path, new_home: &Path, aside: &Path) -> Result<()> {
    let existed = new_home.exists();
    if existed {
        fs::rename(new_home, aside)?;
        log::crash_point("restore_set_aside");
    }
    if let Err(e) = fs::rename(staging, new_home) {
        if existed {
            fs::rename(aside, new_home)?;
        }
        return Err(e.into());
    }
    if existed {
        // Only what was checked is removed.
        drop_revocations(aside);
    }
    Ok(())
}

/// Makes the tree under `root` durable: every written file and every folder, then one drive flush.
fn flush_copies(c: &Counts, root: &Path) -> Result<()> {
    // All the folders, not only those the copy made: the log's and each project's hold names too.
    let mut dirs = Vec::new();
    folders_below(root, &mut dirs)?;
    jig_fs::flush_batch(root, &c.to_sync, &dirs)?;
    Ok(())
}

fn folders_below(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            folders_below(&entry.path(), out)?;
            out.push(entry.path());
        }
    }
    Ok(())
}

/// Copies the first `end` bytes of the log and returns the CRC-32 of what was copied.
fn copy_log_prefix(src: &Path, dst: &Path, end: u64) -> Result<u32> {
    let input = File::open(src)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0u64;
    while pos < end {
        let n = (end - pos).min(buf.len() as u64) as usize;
        input.read_exact_at(&mut buf[..n], pos)?;
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        pos += n as u64;
    }
    jig_fs::full_fsync(&out)?;
    Ok(hasher.finalize())
}

fn crc32_of_file(path: &Path) -> Result<u32> {
    crc32_of_prefix(path, fs::metadata(path)?.len())
}

/// The CRC-32 of the first `len` bytes of `path`.
fn crc32_of_prefix(path: &Path, len: u64) -> Result<u32> {
    let input = File::open(path)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0u64;
    while pos < len {
        let n = (len - pos).min(buf.len() as u64) as usize;
        input.read_exact_at(&mut buf[..n], pos)?;
        hasher.update(&buf[..n]);
        pos += n as u64;
    }
    Ok(hasher.finalize())
}

// ------------------------------------------------------------------------------------------------
// Checks.
// ------------------------------------------------------------------------------------------------

/// What one part of the closure check found. A problem carries the place of its record in the log,
/// and the content it is about.
#[derive(Default)]
struct Closure {
    problems: Vec<(usize, Option<Hash>, String)>,
    contents: HashSet<Hash>,
    proven: Proven,
    /// Those of `proven` a walk of the changes rebuilt: two threads may pass the same link.
    walked: HashSet<Hash>,
}

impl Closure {
    fn note(&mut self, at: usize, content: Option<Hash>, text: String) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push((at, content, text));
        }
    }
}

/// What the pinned trunk needs that the blobs do not have (the first [`MAX_PROBLEMS`]).
fn check_closure(
    blobs: &BlobView,
    records: &[TxRecord],
    progress: Option<&BackupProgress>,
    proven: &mut Proven,
) -> (Vec<String>, u64) {
    if let Some(p) = progress {
        let all: HashSet<Hash> = records.iter().map(|r| r.manifest).collect();
        p.manifests.store(all.len() as u64, Ordering::Relaxed);
        p.manifests_checked.store(0, Ordering::Relaxed);
    }
    let mut all = Closure::default();
    let mut seen_manifests: HashSet<Hash> = HashSet::new();
    let mut manifests: Vec<(usize, &TxRecord)> = Vec::new();
    for (at, record) in records.iter().enumerate() {
        if let Some(notes) = record.dossier.notes
            && all.contents.insert(notes)
            && !blobs.has(&notes)
        {
            all.note(
                at,
                Some(notes),
                tr!(es: "las notas {notes} de {} no están", en: "the notes {notes} of {} are missing", record.id),
            );
        }
        if seen_manifests.insert(record.manifest) {
            manifests.push((at, record));
        }
    }
    // Each thread takes runs of the log, so its walk mostly goes from one record to the next.
    let before: &Proven = proven;
    let parts = spread(&manifests, |records| {
        closure_of(blobs, records, progress, before)
    });
    for part in parts {
        all.problems.extend(part.problems);
        all.contents.extend(part.contents);
        proven.extend(part.proven);
        all.walked.extend(part.walked);
    }
    count_rebuilt(all.walked.len() as u64);
    // In the order of the log, each content told once: by the first record that names it.
    all.problems.sort_by_key(|p| p.0);
    let mut told = HashSet::new();
    let problems = (all.problems.into_iter())
        .filter(|(_, content, _)| content.is_none_or(|h| told.insert(h)))
        .map(|(.., text)| text)
        .take(MAX_PROBLEMS)
        .collect();
    (problems, all.contents.len() as u64)
}

fn closure_of<'a>(
    blobs: &BlobView,
    records: &mut dyn Iterator<Item = &'a (usize, &'a TxRecord)>,
    progress: Option<&BackupProgress>,
    before: &Proven,
) -> Closure {
    let sets = [&blobs.packs];
    let source = blobs.source(&sets);
    let mut trees = Trees::new(
        |h: &Hash| source.record(h),
        |h: &Hash| blobs.read_verified(h),
        true,
    );
    let mut found = Closure::default();
    for &(at, record) in records {
        if let Some(p) = progress {
            p.manifests_checked.fetch_add(1, Ordering::Relaxed);
        }
        let content = |found: &mut Closure, path: &str, entry: &Entry| {
            if matches!(entry.kind, EntryKind::Dir) || !found.contents.insert(entry.hash) {
                return;
            }
            if !blobs.has_content(&entry.hash, entry.size) {
                found.note(
                    at,
                    Some(entry.hash),
                    tr!(es: "el contenido de {path} ({}, {} bytes) en {} falta o está truncado", en: "the content of {path} ({}, {} bytes) in {} is missing or truncated",
                        entry.hash, entry.size, record.id
                    ),
                );
            }
        };
        if !long_way() {
            let mut proved = Vec::new();
            let seen = trees.visit(
                &record.manifest,
                &mut |hash, len| proved.push((hash, len)),
                &mut |path: &str, e: &Entry| content(&mut found, path, e),
            );
            for (hash, len) in proved {
                if !before.contains_key(&hash) {
                    found.proven.insert(hash, len);
                    found.walked.insert(hash);
                }
            }
            match seen {
                Ok(Seen::Record) => continue,
                Ok(Seen::Whole(len)) => {
                    // A loose file says nothing of a copy of it that a pack also holds.
                    if fs::symlink_metadata(blobs.path(&record.manifest)).is_err() {
                        found.proven.insert(record.manifest, len);
                    }
                    continue;
                }
                Err(_) => {}
            }
        }
        let manifest = match blobs
            .manifest(&record.manifest)
            .and_then(|kept| match kept {
                Some((tree, bytes)) => {
                    found.proven.insert(record.manifest, bytes.len() as u64);
                    Ok(tree)
                }
                None => {
                    let bytes = blobs.read_verified(&record.manifest)?;
                    // A loose file says nothing of a copy of it that a pack also holds.
                    if fs::symlink_metadata(blobs.path(&record.manifest)).is_err() {
                        found.proven.insert(record.manifest, bytes.len() as u64);
                    }
                    Manifest::from_bytes(&bytes).map(Arc::new)
                }
            }) {
            Ok(m) => m,
            Err(e) => {
                found.note(
                    at,
                    None,
                    tr!(es: "el manifiesto de {}: {}", en: "the manifest of {}: {}", record.id, e.message),
                );
                continue;
            }
        };
        for (path, entry) in &manifest.entries {
            content(&mut found, path.as_str(), entry);
        }
    }
    found
}

/// Lists the loose blobs under `root` as `(path, expected hex)`; names that are not blobs are problems.
fn list_loose_blobs(root: &Path, report: &mut VerifyReport, name: &str) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for dir in rd.flatten() {
        let prefix = dir.file_name().to_string_lossy().into_owned();
        let is_prefix = prefix.len() == 2 && prefix.chars().all(|c| c.is_ascii_hexdigit());
        if !is_prefix {
            if prefix.starts_with('.') || prefix == "packs" || prefix == manifests::DIR {
                continue;
            }
            report.problem(tr!(es: "{name}: «blobs/{prefix}» no es un blob ni un paquete", en: "{name}: “blobs/{prefix}” is neither a blob nor a pack"
            ));
            continue;
        }
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let rest = file.file_name().to_string_lossy().into_owned();
            if rest.starts_with('.') {
                continue;
            }
            if rest.len() != 62 || !rest.chars().all(|c| c.is_ascii_hexdigit()) {
                report.problem(tr!(es: "{name}: «blobs/{prefix}/{rest}» no es un blob", en: "{name}: “blobs/{prefix}/{rest}” is not a blob"));
                continue;
            }
            out.push((file.path(), format!("{prefix}{rest}").to_ascii_lowercase()));
        }
    }
    out
}

/// Hashes every file with BLAKE3 on a few threads and reports those whose name is not their hash.
fn hash_blobs(files: &[(PathBuf, String)], threads: usize) -> (u64, Vec<String>) {
    let next = AtomicUsize::new(0);
    let lang = jig_types::lang::current();
    let results: Vec<(u64, Vec<String>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1))
            .map(|_| {
                scope.spawn(|| {
                    let _lang = jig_types::lang::enter(Some(lang));
                    let (mut bytes, mut bad) = (0u64, Vec::new());
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((path, expected)) = files.get(i) else {
                            break;
                        };
                        let outcome = File::open(path).and_then(|f| {
                            let mut hasher = blake3::Hasher::new();
                            hasher.update_reader(&f)?;
                            Ok(hasher.finalize().to_hex().to_string())
                        });
                        match outcome {
                            Ok(hex) if hex == *expected => {
                                bytes += fs::metadata(path).map_or(0, |m| m.len());
                            }
                            Ok(_) => {
                                bad.push(tr!(es: "el blob {expected} no coincide con su hash", en: "blob {expected} does not match its hash"))
                            }
                            Err(e) => bad.push(tr!(es: "el blob {expected} no se pudo leer: {e}", en: "blob {expected} could not be read: {e}")),
                        }
                    }
                    (bytes, bad)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| {
                w.join().unwrap_or((
                    0,
                    vec![
                        tr!(es: "un hilo de verificación murió", en: "a verification thread died"),
                    ],
                ))
            })
            .collect()
    });
    let mut bytes = 0;
    let mut bad = Vec::new();
    for (b, mut v) in results {
        bytes += b;
        bad.append(&mut v);
    }
    (bytes, bad)
}

/// Checks the packs of a project (the same checks as `BlobStore::verify_packs`): every pack that did
/// not load is a problem; with `deep`, each pack file against the hash its index recorded and every
/// object rebuilt (deltas applied) and compared with its own hash.
fn verify_packs(
    view: &BlobView,
    deep: bool,
    report: &mut VerifyReport,
    name: &str,
    proven: &Proven,
    trusted: &checked::Trusted,
) {
    for p in &view.packs.problems {
        report.problem(tr!(es: "{name}: paquete dañado: {p}", en: "{name}: damaged pack: {p}"));
    }
    if !deep {
        return;
    }
    let unread = |name: &str| trusted.packs.contains(name);
    for pack in view.packs.packs.iter().filter(|p| !unread(&p.name)) {
        let mut hasher = blake3::Hasher::new();
        match File::open(&pack.path).and_then(|f| hasher.update_reader(f).map(|_| ())) {
            Ok(()) if Hash(*hasher.finalize().as_bytes()) == pack.pack_hash => {}
            Ok(()) => report.problem(tr!(es: "{name}: el paquete {} no coincide con su índice", en: "{name}: pack {} does not match its index",
                pack.name
            )),
            Err(e) => report.problem(tr!(es: "{name}: el paquete {}: {e}", en: "{name}: pack {}: {e}", pack.name)),
        }
    }
    let cache = Mutex::new(Cache::new(48 << 20));
    let mut objects: Vec<Object> = Vec::new();
    for (pi, pack) in view.packs.packs.iter().enumerate() {
        if unread(&pack.name) {
            report.reused += view.packs.in_file_order(pi).map_or(0, |o| o.len() as u64);
            continue;
        }
        match view.packs.in_file_order(pi) {
            Ok(found) => objects.extend(found.into_iter().map(|(h, e)| (h, pi, e))),
            Err(e) => report.problem(tr!(es: "{name}: el paquete {}: {}", en: "{name}: pack {}: {}", pack.name, e.message)),
        }
    }
    // Chains of deltas are independent of each other, and so are the manifests: a few threads read
    // them ahead. What they leave is read here.
    let mut ahead = read_objects(&view.packs, &objects, proven);
    let late: Vec<usize> = (0..objects.len())
        .filter(|&i| {
            let hash = &objects[i].0;
            ahead[i].is_none()
                && !proven.contains_key(hash)
                && matches!(view.packs.manifest_record(hash), Ok(Some(_)))
        })
        .collect();
    let rebuilt = spread(&late, |late| {
        late.map(|&i| {
            let found = view.manifest(&objects[i].0);
            (i, found.map(|found| found.map(|_| ())))
        })
        .collect::<Vec<_>>()
    });
    for (i, read) in rebuilt.into_iter().flatten() {
        ahead[i] = Some(read);
    }
    for (at, (hash, _, entry)) in objects.iter().enumerate() {
        let read = match ahead[at].take() {
            Some(read) => read,
            None => match view.packs.manifest_record(hash) {
                Ok(_) if proven.contains_key(hash) => Ok(Some(())),
                Ok(Some(_)) => view.manifest(hash).map(|found| found.map(|_| ())),
                Ok(None) => read_in(&view.packs, &cache, hash).map(|found| found.map(|_| ())),
                Err(e) => Err(e),
            },
        };
        match read {
                Ok(Some(())) => {
                    report.hashed += 1;
                    report.hashed_bytes += entry.size;
                }
                Ok(None) => {
                    report.problem(tr!(es: "{name}: el objeto {hash} del paquete no se leyó", en: "{name}: object {hash} of the pack was not read"))
                }
                Err(e) => report.problem(tr!(es: "{name}: el objeto {hash} del paquete: {}", en: "{name}: object {hash} of the pack: {}",
                    e.message
                )),
            }
    }
}

/// The outcome of reading an object, `None` for those left to the caller.
type Reads = Vec<Option<Result<Option<()>>>>;

/// Threads of one check, whatever the machine: each holds a bounded part of memory.
const CHECK_THREADS: usize = 3;
/// What each thread keeps of the contents whose deltas it has still to read. With the caches of
/// [`read_objects`], this is all the memory of a check that does not come from the size of one file.
const HELD_BYTES: usize = 16 << 20;

fn check_threads() -> usize {
    if long_way() {
        return 1;
    }
    threads().min(CHECK_THREADS)
}

/// Runs `work` once on each thread, which takes short runs of `items` as it goes, in their order, so
/// that no thread is left with the slow end; what each gave.
fn spread<'a, T: Sync, R: Send>(
    items: &'a [T],
    work: impl Fn(&mut dyn Iterator<Item = &'a T>) -> R + Sync,
) -> Vec<R> {
    let threads = check_threads();
    if threads < 2 || items.len() < 2 * threads {
        return vec![work(&mut items.iter())];
    }
    let lang = jig_types::lang::current();
    let size = items.len().div_ceil(threads * 16);
    let next = AtomicUsize::new(0);
    let (work, next) = (&work, &next);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(move || {
                    let _lang = jig_types::lang::enter(Some(lang));
                    let mut runs = std::iter::from_fn(|| {
                        let from = next.fetch_add(size, Ordering::Relaxed);
                        let to = items.len().min(from + size);
                        (from < to).then(|| &items[from..to])
                    })
                    .flatten();
                    (work(&mut runs), rebuilt_here())
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                let (out, rebuilt) = worker
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e));
                count_rebuilt(rebuilt);
                out
            })
            .collect()
    })
}

/// An object of a pack: its content, the pack and its entry there.
type Object = (Hash, usize, crate::pack::Entry);

/// Reads and checks every object of `objects` that is neither a manifest record nor
/// already proven. A few threads take one chain of deltas at a time and go down it from its base, so
/// each delta is applied once. An object is only passed from a base that checked; any other, and any
/// that does not check this way, is read by [`read_in`], which says what is wrong with it.
fn read_objects(packs: &PackSet, objects: &[Object], proven: &Proven) -> Reads {
    let mut out: Reads = objects.iter().map(|_| None).collect();
    let threads = check_threads();
    if threads < 2 || objects.len() < 64 {
        return out;
    }
    let wanted: Vec<usize> = (0..objects.len())
        .filter(|&i| {
            let hash = &objects[i].0;
            !proven.contains_key(hash) && matches!(packs.manifest_record(hash), Ok(None))
        })
        .collect();
    let place: HashMap<Hash, usize> = wanted.iter().map(|&i| (objects[i].0, i)).collect();
    // The deltas that rest on each object; a delta whose base is elsewhere starts a chain.
    let mut over: Vec<Vec<usize>> = objects.iter().map(|_| Vec::new()).collect();
    let mut roots = Vec::new();
    for &i in &wanted {
        let entry = &objects[i].2;
        match place.get(&entry.base) {
            Some(&base) if entry.depth > 0 => over[base].push(i),
            _ => roots.push(i),
        }
    }
    let next = AtomicUsize::new(0);
    let lang = jig_types::lang::current();
    let work = || {
        let _lang = jig_types::lang::enter(Some(lang));
        let cache = Mutex::new(Cache::new((48 << 20) / threads));
        let mut done: Vec<(usize, Result<Option<()>>)> = Vec::new();
        // Depth first, each with the content of its base while there is room for it.
        let mut todo: Vec<(usize, Option<Arc<Vec<u8>>>)> = Vec::new();
        let mut held = 0;
        loop {
            let root = || Some((*roots.get(next.fetch_add(1, Ordering::Relaxed))?, None));
            let Some((i, base)) = todo.pop().or_else(root) else {
                break;
            };
            let (hash, pi, entry) = &objects[i];
            let pi = *pi;
            let direct = match &base {
                Some(base) => match packs.record_at(pi, entry) {
                    Ok((Some(_), payload)) => delta::apply(base, &payload).ok(),
                    _ => None,
                },
                None if entry.depth == 0 => match packs.record_at(pi, entry) {
                    Ok((None, content)) => Some(content),
                    _ => None,
                },
                None => None,
            };
            // The last delta of a base lets go of it.
            if let Some(base) = base.and_then(Arc::into_inner) {
                held -= base.len();
            }
            let direct = direct.filter(|d| d.len() as u64 == entry.size && Hash::of(d) == *hash);
            let read = match direct {
                Some(content) => Ok(Some(content)),
                None => read_in(packs, &cache, hash),
            };
            let (content, read) = match read {
                Ok(Some(content)) => (Some(content), Ok(Some(()))),
                Ok(None) => (None, Ok(None)),
                Err(e) => (None, Err(e)),
            };
            done.push((i, read));
            if over[i].is_empty() {
                continue;
            }
            let content = content.filter(|c| held + c.len() <= HELD_BYTES).map(|c| {
                held += c.len();
                Arc::new(c)
            });
            todo.extend(over[i].iter().rev().map(|&next| (next, content.clone())));
        }
        done
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        for worker in workers {
            let done = worker
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e));
            for (i, read) in done {
                out[i] = Some(read);
            }
        }
    });
    out
}

/// A path the records give to the blob that `problem` names.
fn path_of<'a>(records: &'a [TxRecord], problem: &str) -> Option<&'a str> {
    records.iter().flat_map(|r| &r.changes).find_map(|c| {
        let entry = match &c.op {
            ChangeOp::Add(e) | ChangeOp::Delete(e) => e,
            ChangeOp::Modify { to, .. } => to,
        };
        problem
            .contains(&entry.hash.to_hex())
            .then(|| c.path.as_str())
    })
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get().min(4))
}

fn read_manifest_file(dir: &Path) -> Result<BackupManifest> {
    let raw = fs::read(dir.join(MANIFEST_NAME)).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => JigError::not_found(tr!(es: "{} no es un respaldo completo (falta {MANIFEST_NAME})", en: "{} is not a complete backup ({MANIFEST_NAME} is missing)",
            dir.display()
        ))
        .server_path(dir),
        _ => e.into(),
    })?;
    let manifest: BackupManifest = serde_json::from_slice(&raw).map_err(|e| {
        JigError::corrupt(
            tr!(es: "{MANIFEST_NAME} ilegible: {e}", en: "unreadable {MANIFEST_NAME}: {e}"),
        )
    })?;
    if manifest.format != BACKUP_FORMAT {
        return Err(JigError::corrupt(
            tr!(es: "el respaldo tiene formato {} y esta versión entiende {BACKUP_FORMAT}", en: "the backup has format {} and this version reads {BACKUP_FORMAT}",
                manifest.format
            ),
        ));
    }
    check_names(&manifest)?;
    Ok(manifest)
}

/// The names of `backup.json` become paths of the backup and of the restored home: none may leave them.
fn check_names(manifest: &BackupManifest) -> Result<()> {
    for project in &manifest.projects {
        crate::validate_name(&project.name)?;
        for t in &project.trunks {
            jig_types::trunk::valid_name(&t.name)?;
        }
    }
    if let Some(dir) = manifest
        .home_dirs
        .iter()
        .find(|d| !HOME_DIRS.contains(&d.as_str()))
    {
        return Err(JigError::corrupt(
            tr!(es: "{MANIFEST_NAME} nombra una carpeta que un respaldo no lleva: {dir:?}", en: "{MANIFEST_NAME} names a folder that a backup does not carry: {dir:?}"
            ),
        ));
    }
    Ok(())
}

/// Checks one project of a backup (or of a restored home) against what `expected` says.
fn verify_project(
    project_root: &Path,
    expected: &ProjectBackup,
    deep: bool,
    built: Option<&(Proven, checked::Trusted)>,
    report: &mut VerifyReport,
) {
    let name = &expected.name;
    match fs::read(project_root.join("project.json"))
        .map_err(JigError::from)
        .and_then(|raw| {
            serde_json::from_slice::<ProjectInfo>(&raw)
                .map_err(|e| JigError::corrupt(format!("project.json: {e}")))
        }) {
        Ok(info)
            if info.name == *name
                && (info.format_version == FORMAT_VERSION
                    || info.format_version == FORMAT_VERSION_PACKS
                    || info.format_version == FORMAT_VERSION_TRUNKS
                    || info.format_version == FORMAT_VERSION_ZSTD) => {}
        Ok(info) => report.problem(tr!(es: "{name}: project.json dice «{}» versión de formato {}", en: "{name}: project.json says “{}” format version {}",
            info.name, info.format_version
        )),
        Err(e) => report.problem(format!("{name}: project.json: {}", e.message)),
    }
    let log_path = project_root.join("log").join("trunk.log");
    let scan = match log::scan_readonly(&log_path) {
        Ok(s) => s,
        Err(e) => {
            report
                .problem(tr!(es: "{name}: el registro: {}", en: "{name}: the log: {}", e.message));
            return;
        }
    };
    if scan.end != scan.len {
        report.problem(tr!(es: "{name}: el registro tiene {} bytes sobrantes o dañados al final", en: "{name}: the log has {} extra or damaged bytes at the end",
            scan.len - scan.end
        ));
    }
    if scan.end != expected.log_len || scan.records.len() as u64 != expected.tip {
        report.problem(tr!(es: "{name}: el registro llega a @{} ({} bytes) y el respaldo anotó @{} ({} bytes)", en: "{name}: the log reaches @{} ({} bytes) and the backup recorded @{} ({} bytes)",
            scan.records.len(),
            scan.end,
            expected.tip,
            expected.log_len
        ));
    }
    match crc32_of_file(&log_path) {
        Ok(crc) if crc == expected.log_crc32 => {}
        Ok(_) => report.problem(tr!(es: "{name}: el CRC del registro no coincide", en: "{name}: the CRC of the log does not match")),
        Err(e) => report.problem(tr!(es: "{name}: el registro no se pudo leer: {}", en: "{name}: the log could not be read: {}",
            e.message
        )),
    }
    let tip_manifest = scan
        .records
        .last()
        .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex());
    if tip_manifest != expected.tip_manifest {
        report.problem(tr!(es: "{name}: el manifiesto de la punta no es el anotado", en: "{name}: the manifest of the tip is not the recorded one"
        ));
    }
    let mut all_records = scan.records.clone();
    for t in &expected.trunks {
        let tname = format!("{name}/{}", t.name);
        let tlog = crate::trunks::trunk_dir(project_root, &t.name)
            .join("log")
            .join("trunk.log");
        match log::scan_readonly(&tlog) {
            Ok(ts) => {
                if ts.end != ts.len {
                    report.problem(tr!(es: "{tname}: el registro tiene bytes sobrantes o dañados al final", en: "{tname}: the log has extra or damaged bytes at the end"
                    ));
                }
                if ts.end != t.log_len || ts.records.len() as u64 != t.tip {
                    report.problem(tr!(es: "{tname}: el registro llega a @{} ({} bytes) y el respaldo anotó @{} ({} bytes)", en: "{tname}: the log reaches @{} ({} bytes) and the backup recorded @{} ({} bytes)",
                        ts.records.len(),
                        ts.end,
                        t.tip,
                        t.log_len
                    ));
                }
                match crc32_of_file(&tlog) {
                    Ok(crc) if crc == t.log_crc32 => {}
                    _ => report.problem(tr!(es: "{tname}: el CRC del registro no coincide", en: "{tname}: the CRC of the log does not match")),
                }
                let tip_manifest = ts
                    .records
                    .last()
                    .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex());
                if tip_manifest != t.tip_manifest {
                    report.problem(tr!(es: "{tname}: el manifiesto de la punta no es el anotado", en: "{tname}: the manifest of the tip is not the recorded one"
                    ));
                }
                all_records.extend(ts.records);
            }
            Err(e) => report.problem(
                tr!(es: "{tname}: el registro: {}", en: "{tname}: the log: {}", e.message),
            ),
        }
    }
    let blobs_root = project_root.join("blobs");
    let view = BlobView::open(&blobs_root);
    // A check of a backup on its own reads everything again: it may be long after it was made.
    let none = (Proven::new(), checked::Trusted::default());
    let (mut proven, trusted) = match built {
        Some(built) => (&built.0, &built.1),
        None => (&none.0, &none.1),
    };
    let mut checked = Proven::new();
    let mut contents = 0;
    if built.is_none() {
        let (problems, found) = check_closure(&view, &all_records, None, &mut checked);
        proven = &checked;
        for p in problems {
            report.problem(format!("{name}: {p}"));
        }
        contents = found;
    }
    verify_packs(&view, deep, report, name, proven, trusted);
    if deep {
        let mut files = list_loose_blobs(&blobs_root, report, name);
        let listed = files.len();
        files.retain(|(path, _)| !trusted.files.contains(path));
        report.reused += (listed - files.len()) as u64;
        let (bytes, bad) = hash_blobs(&files, threads());
        // In the order of the history, each record finds the tree it rests on already rebuilt; in
        // the order of the folders, each one walked its chain again.
        let order: HashMap<Hash, usize> = (all_records.iter().enumerate())
            .map(|(at, r)| (r.manifest, at))
            .collect();
        let mut records = manifests::list_records_in(&blobs_root, &|| {});
        records.sort_by_key(|(hash, ..)| order.get(hash).copied().unwrap_or(usize::MAX));
        let mut unproven = Vec::new();
        for (hash, path, _, _) in records {
            if trusted.files.contains(&path) {
                report.reused += 1;
                continue;
            }
            if let Some(len) = proven.get(&hash) {
                report.hashed += 1;
                report.hashed_bytes += len;
                continue;
            }
            unproven.push(hash);
        }
        let rebuilt = spread(&unproven, |hashes| {
            hashes
                .map(|hash| {
                    let found = view.manifest(hash);
                    (*hash, found.map(|found| found.map(|(_, b)| b.len() as u64)))
                })
                .collect::<Vec<_>>()
        });
        // The problems in the order of the history, whichever thread found them.
        let mut rebuilt: Vec<_> = rebuilt.into_iter().flatten().collect();
        rebuilt.sort_by_key(|(hash, _)| order.get(hash).copied().unwrap_or(usize::MAX));
        for (hash, found) in rebuilt {
            match found {
                Ok(Some(len)) => {
                    report.hashed += 1;
                    report.hashed_bytes += len;
                }
                Ok(None) => {}
                Err(e) => report.problem(tr!(es: "{name}: el manifiesto {hash}: {}", en: "{name}: manifest {hash}: {}", e.message)),
            }
        }
        report.hashed += files.len() as u64 - bad.len() as u64;
        report.hashed_bytes += bytes;
        for b in bad {
            match path_of(&all_records, &b) {
                Some(path) => report.problem(format!("{name}: {b} ({path})")),
                None => report.problem(format!("{name}: {b}")),
            }
        }
    }
    report.projects.push(ProjectVerify {
        name: name.clone(),
        records: scan.records.len() as u64,
        contents,
    });
}

/// Checks the backup in `dir`: every record by its CRC and id chain, the log against the length,
/// CRC and tip the manifest recorded, the closure of the trunk (every manifest and content present
/// with the right size) and, unless `quick`, every blob by its BLAKE3 hash.
///
/// `only` limits the check to those projects (empty: all). Problems are collected in the report, not
/// returned as an error; use [`VerifyReport::into_result`] when any problem should fail.
pub fn verify_backup(dir: &Path, quick: bool, only: &[String]) -> Result<VerifyReport> {
    if is_partial(dir) {
        return Err(JigError::invalid(
            tr!(es: "{} es un respaldo que no terminó: usa uno completo", en: "{} is a backup that did not finish: use a complete one", dir.display()),
        )
        .server_path(dir));
    }
    verify_dir(dir, quick, only, None)
}

/// Whether `name` is that of a backup still being built, or cut while it was.
fn is_partial_name(name: &str) -> bool {
    name.starts_with(&format!(".{BACKUP_PREFIX}")) && name.ends_with(".partial")
}

fn is_partial(dir: &Path) -> bool {
    // Through links, `.` and `..`: what counts is the folder itself.
    jig_fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .file_name()
        .is_some_and(|n| is_partial_name(&n.to_string_lossy()))
}

/// [`verify_backup`]; with `built`, one for each project of the manifest, for the backup just
/// built: its closure was checked as its blobs were copied and is not walked a second time, and
/// what an earlier backup verified is not read again.
fn verify_dir(
    dir: &Path,
    quick: bool,
    only: &[String],
    built: Option<&[(Proven, checked::Trusted)]>,
) -> Result<VerifyReport> {
    let manifest = read_manifest_file(dir)?;
    let mut report = VerifyReport::default();
    for name in only {
        if !manifest.projects.iter().any(|p| &p.name == name) {
            return Err(JigError::not_found(
                tr!(es: "el respaldo no tiene el proyecto {name}", en: "the backup does not have project {name}"
                ),
            ));
        }
    }
    for (at, expected) in manifest.projects.iter().enumerate() {
        if !only.is_empty() && !only.contains(&expected.name) {
            continue;
        }
        let root = dir.join("projects").join(&expected.name);
        if !root.is_dir() {
            report.problem(tr!(es: "{}: falta su carpeta en el respaldo", en: "{}: its folder is missing from the backup",
                expected.name
            ));
            continue;
        }
        let proven = built.and_then(|all| all.get(at));
        verify_project(&root, expected, !quick, proven, &mut report);
    }
    Ok(report)
}

// ------------------------------------------------------------------------------------------------
// Backup.
// ------------------------------------------------------------------------------------------------

/// `YYYYMMDDTHHMMSSZ` of a time in milliseconds since the epoch (UTC).
fn utc_stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn backup_project(
    src: &Path,
    dst: &Path,
    name: &str,
    c: &mut Counts,
    since: Since<'_>,
) -> Result<(ProjectBackup, Verified)> {
    fs::create_dir_all(dst.join("log"))?;
    // 1. Small state first: it can only describe a trunk at or before the pin taken next.
    for file in STATE_FILES {
        copy_file_if_exists(&src.join(file), &dst.join(file), c)?;
    }
    for dir in STATE_DIRS {
        copy_tree(&src.join(dir), &dst.join(dir), false, c)?;
    }
    // 2. Pin the log at its last complete frame and copy exactly that much.
    let src_log = src.join("log").join("trunk.log");
    let scan = log::scan_readonly(&src_log)?;
    let log_crc32 = copy_log_prefix(&src_log, &dst.join("log").join("trunk.log"), scan.end)?;
    // The extra trunks (P1): their small state, then their logs pinned the same way. Whatever their
    // records name must be in the copy too.
    let mut trunks = Vec::new();
    let mut all_records = scan.records.clone();
    if let Ok(rd) = fs::read_dir(src.join(crate::TRUNKS_DIR)) {
        let mut dirs: Vec<_> = rd.flatten().collect();
        dirs.sort_by_key(|e| e.file_name());
        for entry in dirs {
            let slug = entry.file_name().to_string_lossy().into_owned();
            if slug.starts_with('.') || !entry.path().join(crate::META_FILE).is_file() {
                continue;
            }
            let tsrc = entry.path();
            let tdst = dst.join(crate::TRUNKS_DIR).join(&slug);
            fs::create_dir_all(tdst.join("log"))?;
            copy_file_if_exists(
                &tsrc.join(crate::META_FILE),
                &tdst.join(crate::META_FILE),
                c,
            )?;
            for dir in STATE_DIRS {
                copy_tree(&tsrc.join(dir), &tdst.join(dir), false, c)?;
            }
            let meta: crate::TrunkMeta =
                serde_json::from_slice(&fs::read(tsrc.join(crate::META_FILE))?)
                    .map_err(|e| JigError::corrupt(format!("trunk.json of {slug}: {e}")))?;
            let tlog = tsrc.join("log").join("trunk.log");
            let tscan = log::scan_readonly(&tlog)?;
            let tcrc = copy_log_prefix(&tlog, &tdst.join("log").join("trunk.log"), tscan.end)?;
            trunks.push(TrunkBackup {
                name: meta.name,
                tip: tscan.records.len() as u64,
                log_len: tscan.end,
                log_crc32: tcrc,
                tip_manifest: tscan
                    .records
                    .last()
                    .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex()),
            });
            all_records.extend(tscan.records);
        }
    }
    log::crash_point("backup_copying");
    // 3. Blobs: whatever exists now is a superset of what the pinned records need. Complete the copy
    // until the closure holds (a blob can move to a pack while it is being listed).
    let blobs_dst = dst.join("blobs");
    let mut missing = Vec::new();
    let mut packed = (0u64, 0u64);
    let mut proven = Proven::new();
    let mut listing = None;
    let mut trusted = None;
    let src_blobs = src.join("blobs");
    // Where each log ends in `all_records`, to leave out what was already checked of each.
    let logs: Vec<(String, u64, u64, PathBuf)> = std::iter::once((
        String::new(),
        scan.records.len() as u64,
        scan.end,
        dst.join("log").join("trunk.log"),
    ))
    .chain(trunks.iter().map(|t| {
        let log = crate::trunks::trunk_dir(dst, &t.name).join("log");
        (t.name.clone(), t.tip, t.log_len, log.join("trunk.log"))
    }))
    .collect();
    for attempt in 0..CLOSURE_ATTEMPTS {
        let mut blob_counts = Counts {
            progress: c.progress.clone(),
            counted: true,
            ..Counts::default()
        };
        copy_blobs(
            &src.join("blobs"),
            &blobs_dst,
            attempt > 0,
            &mut blob_counts,
        )?;
        c.add(blob_counts);
        let view = BlobView::open(&blobs_dst);
        if since.note.is_some() || since.take_note {
            listing = Some(checked::Listing::take(
                &src_blobs,
                &blobs_dst,
                since.started,
            )?);
        }
        trusted = match (since.note, &listing) {
            (Some(note), Some(listing)) => {
                let written = c.to_sync.iter().map(PathBuf::as_path).collect();
                match unchecked(note, &logs, &all_records)? {
                    Some(records) => listing
                        .trust(note, &blobs_dst, &written, &view.packs)
                        // Nothing left unread (all was copied, not cloned): the whole closure is
                        // walked, which also rebuilds the manifests the final check would.
                        .filter(|t| !t.files.is_empty() || !t.packs.is_empty())
                        .map(|t| (t, records)),
                    None => None,
                }
            }
            _ => None,
        };
        let records = trusted.as_ref().map_or(&all_records, |(_, r)| r);
        missing = check_closure(&view, records, c.progress.as_deref(), &mut proven).0;
        packed = (
            view.packs.walk().map_while(Result::ok).count() as u64,
            view.packs.packs.iter().map(|p| p.pack_len).sum(),
        );
        if missing.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !missing.is_empty() {
        return Err(JigError::corrupt(
            tr!(es: "el proyecto {name} no tiene todo lo que su registro nombra (el almacén vivo está dañado o se está reorganizando): {}", en: "project {name} lacks part of what its log names (the live store is damaged or being reorganized): {}",
                missing.join("; ")
            ),
        ));
    }
    let files = c.cloned + c.copied;
    complete_bases(&src_blobs, &blobs_dst, c)?;
    if listing.is_some() && c.cloned + c.copied != files {
        listing = Some(checked::Listing::take(
            &src_blobs,
            &blobs_dst,
            since.started,
        )?);
    }
    let (mut blobs, mut blob_bytes) = (0u64, 0u64);
    count_blobs(&blobs_dst, &mut blobs, &mut blob_bytes);
    blobs += packed.0;
    blob_bytes += packed.1;
    let project = ProjectBackup {
        name: name.to_string(),
        tip: scan.records.len() as u64,
        log_len: scan.end,
        log_crc32,
        tip_manifest: scan
            .records
            .last()
            .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex()),
        blobs,
        blob_bytes,
        trunks,
    };
    let note = listing.filter(|_| since.take_note).map(|listing| {
        let logs = std::iter::once((String::new(), project.tip, project.log_len, log_crc32))
            .chain((project.trunks.iter()).map(|t| (t.name.clone(), t.tip, t.log_len, t.log_crc32)))
            .collect();
        listing.note(name, logs)
    });
    let trusted = trusted.map_or_else(checked::Trusted::default, |(t, _)| t);
    Ok((project, ((proven, trusted), note)))
}

/// What the closure check of one project starts from.
#[derive(Clone, Copy)]
struct Since<'a> {
    /// When this backup started.
    started: u64,
    /// What the last backup here noted of this project.
    note: Option<&'a checked::ProjectNote>,
    /// Whether this backup notes what it verifies (not with `quick`).
    take_note: bool,
}

/// What the final verification of a project needs, and its note for the next backup.
type Verified = ((Proven, checked::Trusted), Option<checked::ProjectNote>);

/// The records `note` does not cover, when every log it noted that is still here starts as it did.
fn unchecked(
    note: &checked::ProjectNote,
    logs: &[(String, u64, u64, PathBuf)],
    all: &[TxRecord],
) -> Result<Option<Vec<TxRecord>>> {
    let mut out = Vec::new();
    let mut at = 0;
    for (trunk, records, len, path) in logs {
        let mut skip = 0;
        if let Some((_, noted, noted_len, crc)) = note.logs.iter().find(|l| l.0 == *trunk) {
            if noted > records || noted_len > len || crc32_of_prefix(path, *noted_len)? != *crc {
                return Ok(None);
            }
            skip = *noted;
        }
        out.extend_from_slice(&all[at + skip as usize..at + *records as usize]);
        at += *records as usize;
    }
    Ok(Some(out))
}

fn count_blobs(root: &Path, blobs: &mut u64, bytes: &mut u64) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for dir in rd.flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "packs" {
            continue;
        }
        if name == manifests::DIR {
            count_blobs(&dir.path(), blobs, bytes);
            continue;
        }
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for f in files.flatten() {
            if let Ok(m) = f.metadata()
                && m.is_file()
            {
                *blobs += 1;
                *bytes += m.len();
            }
        }
    }
}

fn is_backup_name(name: &str) -> bool {
    name.starts_with(BACKUP_PREFIX) && !name.starts_with('.')
}

/// The complete backups in `dest`, oldest first: `(directory name, manifest)`.
pub fn list_backups(dest: &Path) -> Result<Vec<(String, BackupManifest)>> {
    let rd = match fs::read_dir(dest) {
        Ok(rd) => rd,
        Err(e) if is_not_found(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_backup_name(&name) || !entry.path().is_dir() {
            continue;
        }
        if let Ok(manifest) = read_manifest_file(&entry.path()) {
            out.push((name, manifest));
        }
    }
    out.sort_by(|a, b| (a.1.created_unix_ms, &a.0).cmp(&(b.1.created_unix_ms, &b.0)));
    Ok(out)
}

fn apply_retention(dest: &Path, keep: usize, just_made: &str) -> Result<Vec<String>> {
    let all = list_backups(dest)?;
    let mut removed = Vec::new();
    let excess = all.len().saturating_sub(keep.max(1));
    for (name, _) in all.iter().filter(|(n, _)| n != just_made).take(excess) {
        fs::remove_dir_all(dest.join(name))?;
        removed.push(name.clone());
    }
    if !removed.is_empty() {
        jig_fs::sync_dir(dest)?;
    }
    Ok(removed)
}

fn remove_stale_partials(dest: &Path) {
    let Ok(rd) = fs::read_dir(dest) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_partial_name(&name)
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_PARTIAL)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Takes a backup of the jig home `home` into a new directory inside `dest`, without stopping the
/// server, verifies it (see [`verify_backup`]) and applies the retention.
///
/// The backup is built in `.jig-backup-…partial` and renamed to `jig-backup-<UTC time>` only when it
/// is complete and verified, so a crash or a failed check leaves no backup that looks usable.
pub fn backup(home: &Path, dest: &Path, options: &BackupOptions) -> Result<BackupReport> {
    backup_with_progress(home, dest, options, None)
}

/// [`backup`], counting in `progress` what it has done so far.
pub fn backup_with_progress(
    home: &Path,
    dest: &Path,
    options: &BackupOptions,
    progress: Option<Arc<BackupProgress>>,
) -> Result<BackupReport> {
    let projects_dir = home.join("projects");
    if !projects_dir.is_dir() {
        return Err(JigError::not_found(tr!(es: "{} no es un hogar de jig (no tiene projects/)", en: "{} is not a jig home (it has no projects/)",
            home.display()
        ))
        .server_path(home));
    }
    let names = {
        let all = list_projects(home)?;
        if options.projects.is_empty() {
            all
        } else {
            for p in &options.projects {
                if !all.contains(p) {
                    return Err(JigError::not_found(
                        tr!(es: "el proyecto {p} no existe", en: "project {p} does not exist"),
                    ));
                }
            }
            options.projects.clone()
        }
    };
    fs::create_dir_all(dest)?;
    let dest = jig_fs::canonicalize(dest)?;
    if dest.starts_with(jig_fs::canonicalize(&projects_dir)?) {
        return Err(JigError::invalid(
            tr!(es: "el destino del respaldo no puede estar dentro de projects/ del hogar", en: "the backup destination cannot be inside projects/ of the home"),
        ));
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dest.join(LOCK_NAME))?;
    // A short wait: a process forked elsewhere in this program holds a copy of the descriptor of the
    // backup that just ended until it runs its program, and that is not a backup running.
    if !jig_fs::lock_exclusive_within(&lock, Duration::from_secs(2))? {
        return Err(JigError::new(
            ErrorCode::Busy,
            tr!(es: "ya hay un respaldo corriendo hacia {}", en: "a backup to {} is already running", dest.display()),
        )
        .server_path(&dest));
    }
    remove_stale_partials(&dest);

    let created = now_ms();
    let base = format!("{BACKUP_PREFIX}{}", utc_stamp(created));
    let mut final_name = base.clone();
    let mut n = 1;
    while dest.join(&final_name).exists() || dest.join(format!(".{final_name}.partial")).exists() {
        n += 1;
        final_name = format!("{base}-{n}");
    }
    let staging = dest.join(format!(".{final_name}.partial"));
    let earlier = if options.quick || options.full {
        None
    } else {
        let source_home = std::path::absolute(home)?.to_string_lossy().into_owned();
        // Only the newest backup of this home: one without a note of its own means all is read.
        list_backups(&dest)?
            .into_iter()
            .rev()
            .find(|(_, m)| m.source_home == source_home)
            .and_then(|(name, _)| checked::read(&dest.join(name), &source_home))
    };
    let result = build_backup(
        home,
        &staging,
        &names,
        created,
        options,
        progress,
        earlier.as_ref(),
    );
    let (manifest, counts, copy_ms, verify) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    let final_dir = dest.join(&final_name);
    log::crash_point("backup_publish");
    fs::rename(&staging, &final_dir)?;
    log::crash_point("backup_renamed");
    jig_fs::sync_dir(&dest)?;
    let removed = match options.keep {
        Some(keep) => apply_retention(&dest, keep, &final_name)?,
        None => Vec::new(),
    };
    Ok(BackupReport {
        dir: final_dir,
        manifest,
        cloned: counts.cloned,
        copied: counts.copied,
        bytes: counts.bytes,
        copy_ms,
        verify_ms: verify.0,
        hashed: verify.1,
        reused: verify.2,
        removed,
    })
}

type Built = (BackupManifest, Counts, u64, (u64, u64, u64));

fn build_backup(
    home: &Path,
    staging: &Path,
    names: &[String],
    created: u64,
    options: &BackupOptions,
    progress: Option<Arc<BackupProgress>>,
    earlier: Option<&checked::Note>,
) -> Result<Built> {
    let copy_started = Instant::now();
    fs::create_dir_all(staging.join("projects"))?;
    let mut counts = Counts {
        progress,
        ..Counts::default()
    };
    let mut projects = Vec::new();
    let mut verified = Vec::new();
    let mut notes = Vec::new();
    for name in names {
        let note = earlier.and_then(|n| n.projects.iter().find(|p| &p.name == name));
        let (project, (built, note)) = backup_project(
            &project_dir(home, name),
            &staging.join("projects").join(name),
            name,
            &mut counts,
            Since {
                started: created,
                note,
                take_note: !options.quick,
            },
        )?;
        projects.push(project);
        verified.push(built);
        notes.extend(note);
    }
    let mut home_dirs = Vec::new();
    for dir in HOME_DIRS {
        if home.join(dir).is_dir() {
            copy_tree(&home.join(dir), &staging.join(dir), false, &mut counts)?;
            home_dirs.push(dir.to_string());
        }
    }
    let revoked = read_revoked(home)?;
    if !revoked.is_empty() {
        write_revoked(staging, &revoked)?;
    }
    copy_runner_records(home, staging, &mut counts)?;
    flush_copies(&counts, staging)?;
    log::crash_point("backup_flushed");
    let manifest = BackupManifest {
        format: BACKUP_FORMAT,
        created_unix_ms: created,
        source_home: std::path::absolute(home)?.to_string_lossy().into_owned(),
        tool: format!("jig-store {}", env!("CARGO_PKG_VERSION")),
        projects,
        home_dirs,
    };
    let json = serde_json::to_vec_pretty(&manifest)?;
    jig_fs::write_atomic(
        &staging.join(MANIFEST_NAME),
        &json,
        jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        },
    )?;
    log::crash_point("backup_manifest");
    let copy_ms = copy_started.elapsed().as_millis() as u64;
    let verify_started = Instant::now();
    let report = verify_dir(staging, options.quick, &[], Some(&verified))?.into_result()?;
    if !options.quick {
        checked::write(staging, &manifest.source_home, notes)?;
    }
    let verify = (
        verify_started.elapsed().as_millis() as u64,
        report.hashed,
        report.reused,
    );
    Ok((manifest, counts, copy_ms, verify))
}

// ------------------------------------------------------------------------------------------------
// Restore.
// ------------------------------------------------------------------------------------------------

/// Restores the backup `backup_dir` into the new home `new_home`.
///
/// Refuses (`Conflict`) when `new_home` exists and is not an empty directory: it never writes over a
/// home. The whole backup is verified first, deeply (see [`verify_backup`]); a backup with any problem
/// restores nothing. The home is built in a staging directory beside `new_home`, each project is
/// opened once with the ordinary recovery and compared with the manifest (same tip, same manifest of
/// the tip, same log), and only then is the staging directory renamed to `new_home`.
pub fn restore(
    backup_dir: &Path,
    new_home: &Path,
    options: &RestoreOptions,
) -> Result<RestoreReport> {
    let manifest = read_manifest_file(backup_dir)?;
    match fs::read_dir(new_home) {
        Ok(_) => {
            if !only_revocations(new_home, new_home)? {
                let cut = match check_unfinished_restore(new_home) {
                    Ok(warning) => warning,
                    Err(e) => Some(e.message),
                };
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "{} ya existe y no está vacío: restaurar nunca escribe sobre un hogar{}", en: "{} already exists and is not empty: restore never writes over a home{}",
                        new_home.display(),
                        cut.map_or_else(String::new, |c| format!(". {c}"))
                    ),
                )
                .server_path(new_home));
            }
        }
        Err(e) if is_not_found(&e) => {}
        Err(_) if new_home.exists() => {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} ya existe y no es una carpeta", en: "{} already exists and is not a folder", new_home.display()),
            )
            .server_path(new_home));
        }
        Err(e) => return Err(e.into()),
    }
    let selected: Vec<&ProjectBackup> = manifest
        .projects
        .iter()
        .filter(|p| options.projects.is_empty() || options.projects.contains(&p.name))
        .collect();
    for name in &options.projects {
        if !manifest.projects.iter().any(|p| &p.name == name) {
            return Err(JigError::not_found(
                tr!(es: "el respaldo no tiene el proyecto {name}", en: "the backup does not have project {name}"
                ),
            ));
        }
    }

    let verify_started = Instant::now();
    let verified = verify_backup(backup_dir, false, &options.projects)?.into_result()?;
    let verify_ms = verify_started.elapsed().as_millis() as u64;

    let parent = new_home
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    fs::create_dir_all(&parent)?;
    let leaf = new_home
        .file_name()
        .ok_or_else(|| JigError::invalid(tr!(es: "el nuevo hogar necesita un nombre de carpeta", en: "the new home needs a folder name")))?
        .to_string_lossy()
        .into_owned();
    // What a restore cut short left: its revocations are taken in whatever else happens.
    let earlier = unfinished::Leftovers::find(&parent, &leaf)?;
    let left = earlier.revoked()?;
    let resumed = earlier.paths();
    // Kept until the home is in place, to say how to finish if this one is cut.
    let note = parent.join(format!(".{leaf}.restoring-{}.from", std::process::id()));
    let asked = unfinished::command(backup_dir, new_home, options);
    jig_fs::write_atomic(
        &note,
        format!("{asked}\n").as_bytes(),
        jig_fs::WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    let staging = parent.join(format!(".{leaf}.restoring-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    let copy_started = Instant::now();
    let outcome = restore_into(backup_dir, &staging, &selected, &manifest, options).and_then(|c| {
        // Before anything serves the new home: nobody revoked anywhere we can see comes back.
        let (mut revoked, mut report) = source_revocations(
            Path::new(&manifest.source_home),
            options.revoked_from.as_deref(),
        )?;
        revoked.extend(read_revoked(backup_dir)?);
        revoked.extend(read_revoked(new_home)?);
        revoked.extend(left);
        report.merged = revoked.len();
        if !revoked.is_empty() {
            write_revoked(&staging, &revoked)?;
        }
        Ok((c, report))
    });
    let (counts, revocations) = match outcome {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            let _ = fs::remove_file(&note);
            return Err(e);
        }
    };
    let aside = parent.join(format!(".{leaf}.replaced-{}", std::process::id()));
    log::crash_point("restore_publish");
    let published = publish(&staging, new_home, &aside)
        .and_then(|()| jig_fs::sync_dir(&parent).map_err(JigError::from));
    if let Err(e) = published {
        let _ = fs::remove_dir_all(&staging);
        let _ = fs::remove_file(&note);
        return Err(e);
    }
    log::crash_point("restore_published");
    // Their entries are in the new home, on disk.
    for dir in &earlier.aside {
        drop_revocations(dir);
    }
    earlier.remove_staging();
    let _ = fs::remove_file(&note);
    Ok(RestoreReport {
        home: new_home.to_path_buf(),
        projects: selected.into_iter().cloned().collect(),
        verify_ms,
        copy_ms: copy_started.elapsed().as_millis() as u64,
        hashed: verified.hashed,
        cloned: counts.cloned,
        copied: counts.copied,
        resumed,
        revocations,
    })
}

fn restore_into(
    backup_dir: &Path,
    staging: &Path,
    selected: &[&ProjectBackup],
    manifest: &BackupManifest,
    options: &RestoreOptions,
) -> Result<Counts> {
    use jig_fs::os::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(staging.join("projects"))?;
    let mut counts = Counts::default();
    for project in selected {
        let src = backup_dir.join("projects").join(&project.name);
        let dst = staging.join("projects").join(&project.name);
        fs::create_dir_all(&dst)?;
        for file in STATE_FILES {
            copy_file_if_exists(&src.join(file), &dst.join(file), &mut counts)?;
        }
        for dir in [
            "log", "blobs", "receipts", "verify", "dossier", "repair", "markers", "folders",
        ] {
            if dir == "folders" && !options.folders {
                fs::create_dir_all(dst.join("folders"))?;
                continue;
            }
            if dir == "blobs" {
                copy_blobs(&src.join(dir), &dst.join(dir), false, &mut counts)?;
            } else {
                copy_tree(&src.join(dir), &dst.join(dir), false, &mut counts)?;
            }
        }
        // The extra trunks (P1) with their state; their cards are left out like the first trunk's.
        copy_tree(
            &src.join(crate::TRUNKS_DIR),
            &dst.join(crate::TRUNKS_DIR),
            false,
            &mut counts,
        )?;
        for t in &project.trunks {
            let tdir = crate::trunks::trunk_dir(&dst, &t.name);
            if !options.folders {
                let cards = tdir.join("folders");
                let _ = fs::remove_dir_all(&cards);
                // What was copied and removed again is not there to be flushed.
                counts.to_sync.retain(|p| !p.starts_with(&cards));
            }
            fs::create_dir_all(tdir.join("folders"))?;
        }
        // The store expects these to exist even when the backup had nothing in them.
        for dir in ["blobs", "log", "folders"] {
            fs::create_dir_all(dst.join(dir))?;
        }
        log::crash_point("restore_copying");
    }
    for dir in &manifest.home_dirs {
        copy_tree(
            &backup_dir.join(dir),
            &staging.join(dir),
            false,
            &mut counts,
        )?;
    }
    copy_runner_records(backup_dir, staging, &mut counts)?;
    flush_copies(&counts, staging)?;
    log::crash_point("restore_flushed");
    // The restored copy must be what the backup recorded: open every project with the ordinary
    // recovery (it may not truncate or fix anything) and compare.
    for project in selected {
        let root = staging.join("projects").join(&project.name);
        let store = Store::open_dir(root.clone(), &project.name)?;
        let got = store.tip().0;
        let tip_manifest = if got == 0 {
            Hash([0; 32]).to_hex()
        } else {
            store.record(jig_types::TxId(got))?.manifest.to_hex()
        };
        let truncated = store.recovery().truncated_bytes;
        drop(store);
        if got != project.tip || tip_manifest != project.tip_manifest || truncated != 0 {
            return Err(JigError::corrupt(
                tr!(es: "el proyecto {} restaurado no coincide con el respaldo (punta @{got} contra @{}, {truncated} bytes cortados)", en: "restored project {} does not match the backup (tip @{got} against @{}, {truncated} bytes cut)",
                    project.name, project.tip
                ),
            ));
        }
        if crc32_of_file(&root.join("log").join("trunk.log"))? != project.log_crc32 {
            return Err(JigError::corrupt(
                tr!(es: "el registro restaurado de {} no coincide con el respaldo", en: "the restored log of {} does not match the backup",
                    project.name
                ),
            ));
        }
        for t in &project.trunks {
            let trunk_store = Store::open_dir(root.clone(), &project.name)
                .and_then(|root_store| root_store.open_trunk(&t.name))?;
            let got = trunk_store.tip().0;
            let tip_manifest = if got == 0 {
                Hash([0; 32]).to_hex()
            } else {
                trunk_store.record(jig_types::TxId(got))?.manifest.to_hex()
            };
            if got != t.tip
                || tip_manifest != t.tip_manifest
                || trunk_store.recovery().truncated_bytes != 0
            {
                return Err(JigError::corrupt(
                    tr!(es: "el tronco {} de {} restaurado no coincide con el respaldo (punta @{got} contra @{})", en: "restored trunk {} of {} does not match the backup (tip @{got} against @{})",
                        t.name, project.name, t.tip
                    ),
                ));
            }
        }
        let _ = fs::remove_dir_all(root.join("blobs").join(".tmp"));
        if options.server_exec {
            crate::allow_server_exec_where_unset(&root)?;
        }
    }
    // A restored home is not an upgraded one: the first start must not turn anything on.
    crate::mark_server_exec_migrated(staging)?;
    Ok(counts)
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;

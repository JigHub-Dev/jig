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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jig_types::{ChangeOp, EntryKind, ErrorCode, Hash, JigError, Manifest, TxRecord};
use serde::{Deserialize, Serialize};

use crate::manifests::{self, Parsed, Source, loose_header};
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
        let mut message = format!(
            "{} problema(s) en el respaldo: {}",
            self.problem_count,
            self.problems.join("; ")
        );
        if more > 0 {
            message.push_str(&format!("; y {more} más"));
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
    dirs: Vec<PathBuf>,
    progress: Option<Arc<BackupProgress>>,
    /// Whether the files copied through this are the ones `progress` counts (the blobs).
    counted: bool,
    /// Directories cloned by one call each.
    whole_dirs: u64,
}

fn is_not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// Copies the regular files under `src` into `dst`, skipping dot-names (temporaries, staging) and
/// anything that vanishes while it is being read. With `only_missing`, files already in `dst` are
/// left alone (blobs are immutable, so a second pass only has to add what the first one missed).
fn copy_tree(src: &Path, dst: &Path, only_missing: bool, c: &mut Counts) -> Result<()> {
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
        c.dirs.push(dst.to_path_buf());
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
            copy_tree(&from, &to, only_missing, c)?;
        } else if file_type.is_file() {
            copy_one(&from, &to, only_missing, c)?;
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
    c.dirs.push(dir.to_path_buf());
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
                c.dirs.push(dst.to_path_buf());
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
                        c.dirs.push(to.clone());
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
        c.dirs.push(dst_packs.clone());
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
    let mut next: Vec<Hash> = manifests::list_records_in(dst)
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
                    c.dirs.push(dir.to_path_buf());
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
            c.dirs.push(dir.to_path_buf());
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
            format!("no se puede leer {}: {e}", file.display()),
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
                return Err(JigError::not_found(format!(
                    "--revoked-from {}: no es una carpeta",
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
                    format!(
                        "el hogar de donde salió el respaldo, {}, puede tener revocaciones que el \
                         respaldo no tiene: {}. Arréglalo o pasa ese hogar, o una copia, con \
                         `--revoked-from <hogar>`",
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

/// The homes a restore of `leaf` set aside and was cut before removing.
fn set_aside(parent: &Path, leaf: &str) -> Result<Vec<PathBuf>> {
    let prefix = format!(".{leaf}.replaced-");
    let mut found = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            found.push(entry.path());
        }
    }
    Ok(found)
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

/// Makes what `copy_tree` wrote durable: submit every written file and directory, then one drive flush.
fn flush_copies(c: &Counts, root: &Path) -> Result<()> {
    for path in &c.to_sync {
        jig_fs::fsync_submit(&File::open(path)?)?;
    }
    for dir in &c.dirs {
        jig_fs::fsync_submit(&File::open(dir)?)?;
    }
    jig_fs::full_fsync_path(root)?;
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
    let input = File::open(path)?;
    let len = input.metadata()?.len();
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
    let mut problems = Vec::new();
    let mut seen_manifests: HashSet<Hash> = HashSet::new();
    let mut seen_contents: HashSet<Hash> = HashSet::new();
    let note = |problems: &mut Vec<String>, text: String| {
        if problems.len() < MAX_PROBLEMS {
            problems.push(text);
        }
    };
    for record in records {
        if let Some(notes) = record.dossier.notes
            && seen_contents.insert(notes)
            && !blobs.has(&notes)
        {
            note(
                &mut problems,
                format!("las notas {notes} de {} no están", record.id),
            );
        }
        if !seen_manifests.insert(record.manifest) {
            continue;
        }
        if let Some(p) = progress {
            p.manifests_checked.fetch_add(1, Ordering::Relaxed);
        }
        let manifest = match blobs
            .manifest(&record.manifest)
            .and_then(|found| match found {
                Some((tree, bytes)) => {
                    proven.insert(record.manifest, bytes.len() as u64);
                    Ok(tree)
                }
                None => {
                    let bytes = blobs.read_verified(&record.manifest)?;
                    // A loose file says nothing of a copy of it that a pack also holds.
                    if fs::symlink_metadata(blobs.path(&record.manifest)).is_err() {
                        proven.insert(record.manifest, bytes.len() as u64);
                    }
                    Manifest::from_bytes(&bytes).map(Arc::new)
                }
            }) {
            Ok(m) => m,
            Err(e) => {
                note(
                    &mut problems,
                    format!("el manifiesto de {}: {}", record.id, e.message),
                );
                continue;
            }
        };
        for (path, entry) in &manifest.entries {
            if matches!(entry.kind, EntryKind::Dir) || !seen_contents.insert(entry.hash) {
                continue;
            }
            if !blobs.has_content(&entry.hash, entry.size) {
                note(
                    &mut problems,
                    format!(
                        "el contenido de {path} ({}, {} bytes) en {} falta o está truncado",
                        entry.hash, entry.size, record.id
                    ),
                );
            }
        }
    }
    (problems, seen_contents.len() as u64)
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
            report.problem(format!(
                "{name}: «blobs/{prefix}» no es un blob ni un paquete"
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
                report.problem(format!("{name}: «blobs/{prefix}/{rest}» no es un blob"));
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
    let results: Vec<(u64, Vec<String>)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.max(1))
            .map(|_| {
                scope.spawn(|| {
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
                                bad.push(format!("el blob {expected} no coincide con su hash"))
                            }
                            Err(e) => bad.push(format!("el blob {expected} no se pudo leer: {e}")),
                        }
                    }
                    (bytes, bad)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| {
                w.join()
                    .unwrap_or((0, vec!["un hilo de verificación murió".into()]))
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
) {
    for p in &view.packs.problems {
        report.problem(format!("{name}: paquete dañado: {p}"));
    }
    if !deep {
        return;
    }
    for pack in &view.packs.packs {
        let mut hasher = blake3::Hasher::new();
        match File::open(&pack.path).and_then(|f| hasher.update_reader(f).map(|_| ())) {
            Ok(()) if Hash(*hasher.finalize().as_bytes()) == pack.pack_hash => {}
            Ok(()) => report.problem(format!(
                "{name}: el paquete {} no coincide con su índice",
                pack.name
            )),
            Err(e) => report.problem(format!("{name}: el paquete {}: {e}", pack.name)),
        }
    }
    let cache = Mutex::new(Cache::new(48 << 20));
    for (pi, pack) in view.packs.packs.iter().enumerate() {
        let objects = view.packs.in_file_order(pi).unwrap_or_else(|e| {
            report.problem(format!("{name}: el paquete {}: {}", pack.name, e.message));
            Vec::new()
        });
        for (hash, entry) in &objects {
            let read = match view.packs.manifest_record(hash) {
                Ok(_) if proven.contains_key(hash) => Ok(Some(())),
                Ok(Some(_)) => view.manifest(hash).map(|found| found.map(|_| ())),
                Ok(None) => read_in(&view.packs, &cache, hash).map(|found| found.map(|_| ())),
                Err(e) => Err(e),
            };
            match read {
                Ok(Some(())) => {
                    report.hashed += 1;
                    report.hashed_bytes += entry.size;
                }
                Ok(None) => {
                    report.problem(format!("{name}: el objeto {hash} del paquete no se leyó"))
                }
                Err(e) => report.problem(format!(
                    "{name}: el objeto {hash} del paquete: {}",
                    e.message
                )),
            }
        }
    }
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
        std::io::ErrorKind::NotFound => JigError::not_found(format!(
            "{} no es un respaldo completo (falta {MANIFEST_NAME})",
            dir.display()
        ))
        .server_path(dir),
        _ => e.into(),
    })?;
    let manifest: BackupManifest = serde_json::from_slice(&raw)
        .map_err(|e| JigError::corrupt(format!("{MANIFEST_NAME} ilegible: {e}")))?;
    if manifest.format != BACKUP_FORMAT {
        return Err(JigError::corrupt(format!(
            "el respaldo tiene formato {} y esta versión entiende {BACKUP_FORMAT}",
            manifest.format
        )));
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
        return Err(JigError::corrupt(format!(
            "{MANIFEST_NAME} nombra una carpeta que un respaldo no lleva: {dir:?}"
        )));
    }
    Ok(())
}

/// Checks one project of a backup (or of a restored home) against what `expected` says.
fn verify_project(
    project_root: &Path,
    expected: &ProjectBackup,
    deep: bool,
    built: Option<&Proven>,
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
        Ok(info) => report.problem(format!(
            "{name}: project.json dice «{}» versión de formato {}",
            info.name, info.format_version
        )),
        Err(e) => report.problem(format!("{name}: project.json: {}", e.message)),
    }
    let log_path = project_root.join("log").join("trunk.log");
    let scan = match log::scan_readonly(&log_path) {
        Ok(s) => s,
        Err(e) => {
            report.problem(format!("{name}: el registro: {}", e.message));
            return;
        }
    };
    if scan.end != scan.len {
        report.problem(format!(
            "{name}: el registro tiene {} bytes sobrantes o dañados al final",
            scan.len - scan.end
        ));
    }
    if scan.end != expected.log_len || scan.records.len() as u64 != expected.tip {
        report.problem(format!(
            "{name}: el registro llega a @{} ({} bytes) y el respaldo anotó @{} ({} bytes)",
            scan.records.len(),
            scan.end,
            expected.tip,
            expected.log_len
        ));
    }
    match crc32_of_file(&log_path) {
        Ok(crc) if crc == expected.log_crc32 => {}
        Ok(_) => report.problem(format!("{name}: el CRC del registro no coincide")),
        Err(e) => report.problem(format!(
            "{name}: el registro no se pudo leer: {}",
            e.message
        )),
    }
    let tip_manifest = scan
        .records
        .last()
        .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex());
    if tip_manifest != expected.tip_manifest {
        report.problem(format!(
            "{name}: el manifiesto de la punta no es el anotado"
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
                    report.problem(format!(
                        "{tname}: el registro tiene bytes sobrantes o dañados al final"
                    ));
                }
                if ts.end != t.log_len || ts.records.len() as u64 != t.tip {
                    report.problem(format!(
                        "{tname}: el registro llega a @{} ({} bytes) y el respaldo anotó @{} ({} bytes)",
                        ts.records.len(),
                        ts.end,
                        t.tip,
                        t.log_len
                    ));
                }
                match crc32_of_file(&tlog) {
                    Ok(crc) if crc == t.log_crc32 => {}
                    _ => report.problem(format!("{tname}: el CRC del registro no coincide")),
                }
                let tip_manifest = ts
                    .records
                    .last()
                    .map_or_else(|| Hash([0; 32]).to_hex(), |r| r.manifest.to_hex());
                if tip_manifest != t.tip_manifest {
                    report.problem(format!(
                        "{tname}: el manifiesto de la punta no es el anotado"
                    ));
                }
                all_records.extend(ts.records);
            }
            Err(e) => report.problem(format!("{tname}: el registro: {}", e.message)),
        }
    }
    let blobs_root = project_root.join("blobs");
    let view = BlobView::open(&blobs_root);
    // A check of a backup on its own reads everything again: it may be long after it was made.
    let none = Proven::new();
    let proven = built.unwrap_or(&none);
    let mut contents = 0;
    if built.is_none() {
        let (problems, found) = check_closure(&view, &all_records, None, &mut Proven::new());
        for p in problems {
            report.problem(format!("{name}: {p}"));
        }
        contents = found;
    }
    verify_packs(&view, deep, report, name, proven);
    if deep {
        let files = list_loose_blobs(&blobs_root, report, name);
        let (bytes, bad) = hash_blobs(&files, threads());
        // In the order of the history, each record finds the tree it rests on already rebuilt; in
        // the order of the folders, each one walked its chain again.
        let order: HashMap<Hash, usize> = (all_records.iter().enumerate())
            .map(|(at, r)| (r.manifest, at))
            .collect();
        let mut records = manifests::list_records_in(&blobs_root);
        records.sort_by_key(|(hash, ..)| order.get(hash).copied().unwrap_or(usize::MAX));
        for (hash, _, _, _) in records {
            if let Some(len) = proven.get(&hash) {
                report.hashed += 1;
                report.hashed_bytes += len;
                continue;
            }
            match view.manifest(&hash) {
                Ok(Some((_, bytes))) => {
                    report.hashed += 1;
                    report.hashed_bytes += bytes.len() as u64;
                }
                Ok(None) => {}
                Err(e) => report.problem(format!("{name}: el manifiesto {hash}: {}", e.message)),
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
    verify_dir(dir, quick, only, None)
}

/// [`verify_backup`]; with `built`, one for each project of the manifest, for the backup just
/// built: its closure was checked as its blobs were copied and is not walked a second time.
fn verify_dir(
    dir: &Path,
    quick: bool,
    only: &[String],
    built: Option<&[Proven]>,
) -> Result<VerifyReport> {
    let manifest = read_manifest_file(dir)?;
    let mut report = VerifyReport::default();
    for name in only {
        if !manifest.projects.iter().any(|p| &p.name == name) {
            return Err(JigError::not_found(format!(
                "el respaldo no tiene el proyecto {name}"
            )));
        }
    }
    for (at, expected) in manifest.projects.iter().enumerate() {
        if !only.is_empty() && !only.contains(&expected.name) {
            continue;
        }
        let root = dir.join("projects").join(&expected.name);
        if !root.is_dir() {
            report.problem(format!(
                "{}: falta su carpeta en el respaldo",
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
    proven: &mut Proven,
) -> Result<ProjectBackup> {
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
    // 3. Blobs: whatever exists now is a superset of what the pinned records need. Complete the copy
    // until the closure holds (a blob can move to a pack while it is being listed).
    let blobs_dst = dst.join("blobs");
    let mut missing = Vec::new();
    let mut packed = (0u64, 0u64);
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
        c.cloned += blob_counts.cloned;
        c.copied += blob_counts.copied;
        c.bytes += blob_counts.bytes;
        c.vanished += blob_counts.vanished;
        c.to_sync.extend(blob_counts.to_sync);
        c.dirs.extend(blob_counts.dirs);
        let view = BlobView::open(&blobs_dst);
        missing = check_closure(&view, &all_records, c.progress.as_deref(), proven).0;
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
        return Err(JigError::corrupt(format!(
            "el proyecto {name} no tiene todo lo que su registro nombra (el almacén vivo está dañado o se está reorganizando): {}",
            missing.join("; ")
        )));
    }
    complete_bases(&src.join("blobs"), &blobs_dst, c)?;
    let (mut blobs, mut blob_bytes) = (0u64, 0u64);
    count_blobs(&blobs_dst, &mut blobs, &mut blob_bytes);
    blobs += packed.0;
    blob_bytes += packed.1;
    Ok(ProjectBackup {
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
    })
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
        if name.starts_with(&format!(".{BACKUP_PREFIX}"))
            && name.ends_with(".partial")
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
        return Err(JigError::not_found(format!(
            "{} no es un hogar de jig (no tiene projects/)",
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
                    return Err(JigError::not_found(format!("el proyecto {p} no existe")));
                }
            }
            options.projects.clone()
        }
    };
    fs::create_dir_all(dest)?;
    let dest = fs::canonicalize(dest)?;
    if dest.starts_with(fs::canonicalize(&projects_dir)?) {
        return Err(JigError::invalid(
            "el destino del respaldo no puede estar dentro de projects/ del hogar",
        ));
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dest.join(LOCK_NAME))?;
    if !jig_fs::lock_exclusive_within(&lock, Duration::ZERO)? {
        return Err(JigError::new(
            ErrorCode::Busy,
            format!("ya hay un respaldo corriendo hacia {}", dest.display()),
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
    let result = build_backup(home, &staging, &names, created, options, progress);
    let (manifest, counts, copy_ms, verify) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };
    let final_dir = dest.join(&final_name);
    fs::rename(&staging, &final_dir)?;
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
        removed,
    })
}

type Built = (BackupManifest, Counts, u64, (u64, u64));

fn build_backup(
    home: &Path,
    staging: &Path,
    names: &[String],
    created: u64,
    options: &BackupOptions,
    progress: Option<Arc<BackupProgress>>,
) -> Result<Built> {
    let copy_started = Instant::now();
    fs::create_dir_all(staging.join("projects"))?;
    let mut counts = Counts {
        progress,
        ..Counts::default()
    };
    let mut projects = Vec::new();
    let mut proven = Vec::new();
    for name in names {
        let mut of_project = Proven::new();
        projects.push(backup_project(
            &project_dir(home, name),
            &staging.join("projects").join(name),
            name,
            &mut counts,
            &mut of_project,
        )?);
        proven.push(of_project);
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
    let copy_ms = copy_started.elapsed().as_millis() as u64;
    let verify_started = Instant::now();
    let report = verify_dir(staging, options.quick, &[], Some(&proven))?.into_result()?;
    let verify = (verify_started.elapsed().as_millis() as u64, report.hashed);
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
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!(
                        "{} ya existe y no está vacío: restaurar nunca escribe sobre un hogar",
                        new_home.display()
                    ),
                )
                .server_path(new_home));
            }
        }
        Err(e) if is_not_found(&e) => {}
        Err(_) if new_home.exists() => {
            return Err(JigError::new(
                ErrorCode::Conflict,
                format!("{} ya existe y no es una carpeta", new_home.display()),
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
            return Err(JigError::not_found(format!(
                "el respaldo no tiene el proyecto {name}"
            )));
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
        .ok_or_else(|| JigError::invalid("el nuevo hogar necesita un nombre de carpeta"))?
        .to_string_lossy()
        .into_owned();
    // A restore cut between its two renames left the target's list here.
    let leftovers = set_aside(&parent, &leaf)?;
    let mut left = BTreeSet::new();
    for dir in &leftovers {
        left.extend(read_revoked(dir)?);
    }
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
            return Err(e);
        }
    };
    let aside = parent.join(format!(".{leaf}.replaced-{}", std::process::id()));
    let published = publish(&staging, new_home, &aside)
        .and_then(|()| jig_fs::sync_dir(&parent).map_err(JigError::from));
    if let Err(e) = published {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    // Their entries are in the new home, on disk.
    for dir in &leftovers {
        drop_revocations(dir);
    }
    Ok(RestoreReport {
        home: new_home.to_path_buf(),
        projects: selected.into_iter().cloned().collect(),
        verify_ms,
        copy_ms: copy_started.elapsed().as_millis() as u64,
        hashed: verified.hashed,
        cloned: counts.cloned,
        copied: counts.copied,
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
    use std::os::unix::fs::DirBuilderExt;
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
                counts.dirs.retain(|p| !p.starts_with(&cards));
            }
            fs::create_dir_all(tdir.join("folders"))?;
        }
        // The store expects these to exist even when the backup had nothing in them.
        for dir in ["blobs", "log", "folders"] {
            fs::create_dir_all(dst.join(dir))?;
        }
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
            return Err(JigError::corrupt(format!(
                "el proyecto {} restaurado no coincide con el respaldo (punta @{got} contra @{}, {truncated} bytes cortados)",
                project.name, project.tip
            )));
        }
        if crc32_of_file(&root.join("log").join("trunk.log"))? != project.log_crc32 {
            return Err(JigError::corrupt(format!(
                "el registro restaurado de {} no coincide con el respaldo",
                project.name
            )));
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
                return Err(JigError::corrupt(format!(
                    "el tronco {} de {} restaurado no coincide con el respaldo (punta @{got} contra @{})",
                    t.name, project.name, t.tip
                )));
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

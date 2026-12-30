#![forbid(unsafe_code)]
//! Content store, manifests and the append-only trunk log of one jig project.
//!
//! Commit protocol (the server's critical section): write blobs and the manifest
//! ([`Store::put_file`], [`Store::put_manifest`]), make them durable with [`Store::sync_blobs`]
//! outside the lock, then [`Store::append`], which only appends the record and flushes the log: the
//! slow flush of other threads' blobs never happens inside the critical section.

mod backup;
mod blobs;
mod cache;
mod copy;
mod delta;
mod log;
mod manifests;
mod mlist;
mod origin;
mod pack;
mod packidx;
mod record;
mod runners;
mod server_exec;
mod tally;
mod trunks;
mod zframe;

use std::ops::RangeBounds;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use jig_types::{Entry, ErrorCode, Hash, JigError, Manifest, RelPath, TxId, TxRecord};

pub use backup::{
    BACKUP_PREFIX, BackupManifest, BackupOptions, BackupProgress, BackupReport, MANIFEST_NAME,
    ProjectBackup, RestoreOptions, RestoreReport, RestoredRevocations, VerifyReport, backup,
    backup_with_progress, blob_files, check_unfinished_restore, list_backups, restore,
    verify_backup,
};
pub use blobs::{BlobCounters, BlobStore};
pub use blobs::{BlobUsage, Reservation, Trial};
pub use cache::ByteLru;
pub use copy::{CopyOptions, CopyReport};
pub use log::{Recovery, TxAbout, TxHead, TxTouched};
pub use manifests::ManifestChain;
pub use mlist::{
    FULL_EVERY, ManifestBase, ManifestRecord, manifest_from_record, manifest_name, manifest_record,
    manifest_record_base,
};
pub use origin::{
    DEFAULT_TRUNK, ORIGIN_FILE, ORIGIN_FORMAT, OriginInfo, ShareMode, TxMap, ancestry, derivatives,
    read_origin, shares_store_with, write_origin,
};
pub use pack::{
    DEFAULT_MAX_DEPTH, PackCheck, PackStats, PreparedRepack, RepackOptions, RepackReport, Series,
};
pub use record::{Record, RecordEncoder};
pub use runners::{read_revoked, revoked_file, seen_file, write_revoked};
pub use server_exec::{
    SERVER_EXEC_FILE, ServerExecMigration, allow_server_exec_where_unset,
    mark_server_exec_migrated, migrate_server_exec, read_server_exec, server_exec_needs_review,
    write_server_exec,
};
pub use trunks::{META_FILE, TRUNKS_DIR, TrunkMeta, trunk_dir};

type Result<T> = std::result::Result<T, JigError>;

/// The on-disk format version written to `project.json` when a project is created.
pub const FORMAT_VERSION: u32 = 1;

/// The version a project gets when its first pack is written (`gc --repack`): an older `jigd`, which
/// does not know packs, refuses to open it instead of reporting the packed blobs as missing.
pub const FORMAT_VERSION_PACKS: u32 = 2;

/// The version a project gets when its first extra trunk is created (P1): an older `jigd`, which
/// does not know trunks, refuses to open it instead of serving only the first one. It also allows packs.
pub const FORMAT_VERSION_TRUNKS: u32 = 3;

/// The version a project gets when its first pack of compressed records (`JIGPACK2`) is written: an
/// older `jigd`, which cannot read them, refuses to open it. It also allows packs and trunks.
pub const FORMAT_VERSION_ZSTD: u32 = 4;

/// The mark of a copy that keeps the history of its trunk: a file of the trunk's own directory
/// ([`Store::dir`]; for the first trunk, the project's). Absent: the copy only has what entered
/// since it was made.
pub const FULL_HISTORY_FILE: &str = "history_full.json";

/// What [`FULL_HISTORY_FILE`] holds, as JSON: `{"version":1,"upto":N}`. It says that the records
/// `@1..=@N` are the server's (no stand-in left), and that every content their changes name and
/// every tree they record is stored here. It is written after all of that is durable, and removed
/// before any of it is taken away. It says nothing of the changes after `@N`. A reader that finds
/// another `version`, or an `upto` beyond its tip, takes it as absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullHistory {
    pub version: u32,
    pub upto: u64,
}

/// Contents of `project.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    /// Project name (also its directory name).
    pub name: String,
    /// Creation time, milliseconds since the Unix epoch.
    pub created_unix_ms: u64,
    /// On-disk format version.
    pub format_version: u32,
    /// UUID (v4) of this project: one created again under the same name gets another. A project
    /// made before it existed gets one the first time it is opened.
    #[serde(default)]
    pub project_id: Option<String>,
}

/// 128 random bits from the kernel, as 32 lowercase hex digits.
pub fn random_id() -> Result<String> {
    Ok(format!("{:032x}", u128::from_ne_bytes(random_bytes()?)))
}

/// A new UUID, version 4.
pub fn random_uuid() -> Result<String> {
    let mut bytes = random_bytes()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

fn random_bytes() -> Result<[u8; 16]> {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The jig home directory: `$JIG_HOME`, or `~/.jig` when unset.
pub fn default_home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("JIG_HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    home.map(|h| PathBuf::from(h).join(".jig"))
        .ok_or_else(|| JigError::invalid("neither JIG_HOME nor HOME is set"))
}

/// Removes what an unfinished creation or deletion of a project or trunk left behind: the staging
/// directories and the projects already backed up and moved aside by `project_delete`. Nothing else
/// is touched, also when dot-prefixed (`projects/.runners` is kept). Call it with the home lock held,
/// before opening projects.
pub fn clean_staging(home: &Path) -> Result<usize> {
    let dir = home.join("projects");
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0;
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|n| is_staging(n) || is_deleted_project(n))
        {
            std::fs::remove_dir_all(entry.path())?;
            removed += 1;
        } else {
            removed += trunks::clean_trunk_staging(&entry.path())?;
        }
    }
    Ok(removed)
}

/// Whether `name` is a staging directory: `.<name>.<pid>-<n>.stage`.
pub(crate) fn is_staging(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|n| n.strip_suffix(".stage"))
        .and_then(|n| n.rsplit_once('.'))
        .and_then(|(of, seq)| Some((of, seq.split_once('-')?)))
        .is_some_and(|(of, (pid, n))| !of.is_empty() && is_number(pid) && is_number(n))
}

/// Whether `name` is a project `project_delete` moved aside: `.deleted-<name>-<ms>`.
fn is_deleted_project(name: &str) -> bool {
    name.strip_prefix(".deleted-")
        .and_then(|n| n.rsplit_once('-'))
        .is_some_and(|(of, ms)| !of.is_empty() && is_number(ms))
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// How many entries a tree of `held` has after `changes`.
pub(crate) fn entries_after(held: u64, changes: &[jig_types::Change]) -> u64 {
    changes.iter().fold(held, |n, change| match change.op {
        jig_types::ChangeOp::Add(_) => n.saturating_add(1),
        jig_types::ChangeOp::Delete(_) => n.saturating_sub(1),
        jig_types::ChangeOp::Modify { .. } => n,
    })
}

/// Directory of project `name` under `home`.
pub fn project_dir(home: &Path, name: &str) -> PathBuf {
    home.join("projects").join(name)
}

/// Names of the projects under `home`, sorted.
pub fn list_projects(home: &Path) -> Result<Vec<String>> {
    let dir = home.join("projects");
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().filter(|n| !n.starts_with('.'))
            && entry.path().join("project.json").is_file()
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Whether `name` can be a project's: 1-128 letters, digits, `-`, `_` or `.`, not starting with `.`.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(JigError::invalid(format!(
            "invalid project name {name:?}: use 1-128 letters, digits, '-', '_' or '.', not starting with '.'"
        )))
    }
}

/// Refuses a new project whose name differs from one of `projects` only in ASCII case.
fn refuse_case_sibling(projects: &Path, name: &str) -> Result<()> {
    let Ok(all) = std::fs::read_dir(projects) else {
        return Ok(());
    };
    for entry in all.flatten() {
        let other = entry.file_name().to_string_lossy().into_owned();
        if other != name && other.eq_ignore_ascii_case(name) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                format!(
                    "project {other} already exists: names do not tell upper from lower case, so {name} cannot be made"
                ),
            ));
        }
    }
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// One open project: blobs, manifests and the trunk log. Safe to share between threads.
#[derive(Debug)]
pub struct Store {
    /// The directory of this trunk: the project directory for the first trunk, `trunks/<slug>` for
    /// the others. Everything a trunk keeps of its own (log, cards, verifier state) lives here.
    dir: PathBuf,
    /// The project directory: blobs, packs and `project.json`, shared by every trunk.
    root: PathBuf,
    /// The name of this trunk.
    trunk: String,
    info: ProjectInfo,
    blobs: std::sync::Arc<BlobStore>,
    log: log::TrunkLog,
    guard: Option<AppendGuard>,
    /// The paths a trunk other than `principal` was born with (its `@1`), read once: 16 bytes of
    /// BLAKE3 each, sorted. The tree itself is not kept: a server holds this for every trunk it
    /// serves, for as long as it lives.
    origin: std::sync::OnceLock<Box<[u128]>>,
    manifest_reads: std::sync::atomic::AtomicU64,
    manifest_puts: std::sync::atomic::AtomicU64,
}

fn path_key(path: &RelPath) -> u128 {
    let mut key = [0u8; 16];
    key.copy_from_slice(&blake3::hash(path.as_str().as_bytes()).as_bytes()[..16]);
    u128::from_le_bytes(key)
}

/// Default ceiling of the parsed manifests kept in memory, for all projects together.
pub const DEFAULT_MANIFEST_CACHE_BYTES: u64 = 8 << 20;
/// The tip, the base of a folder and one more stay however big the tree is: parsing one of a
/// hundred thousand files again for every request costs several times the request.
const MANIFESTS_KEPT: usize = 3;

/// Parsed manifests by project directory and hash: a content never changes under its name.
static MANIFESTS: std::sync::LazyLock<ByteLru<(PathBuf, Hash), Manifest>> =
    std::sync::LazyLock::new(|| ByteLru::keeping(DEFAULT_MANIFEST_CACHE_BYTES, MANIFESTS_KEPT));

/// The last trees rebuilt from their records: what a walk over versions builds the next one on.
static PASSING: std::sync::LazyLock<ByteLru<(PathBuf, Hash), Manifest>> =
    std::sync::LazyLock::new(|| ByteLru::keeping(PASSING_BYTES, 1));
const PASSING_BYTES: u64 = 6 << 20;

/// Lets go of the parsed manifests and of the contents read from packs that nobody asked for in the
/// last `after`, of any project: all of it is read again from disk when asked for. Whether anything
/// left. It also trims the copies of `cat` whose time has come.
pub fn release_unused(after: std::time::Duration) -> bool {
    pack::trim_copies();
    let manifests = MANIFESTS.release_unused(after);
    let passing = PASSING.release_unused(after);
    let about = log::release_unused(after);
    let contents = pack::SHARED_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .release_unused(after);
    manifests || passing || about || contents
}

/// What the manifests in use take now, by [`set_manifest_cache_bytes`]'s count.
pub fn manifest_cache_held() -> u64 {
    MANIFESTS.held()
}

/// Changes that ceiling.
pub fn set_manifest_cache_bytes(bytes: u64) {
    MANIFESTS.set_cap(bytes);
}

/// What a parsed manifest takes in memory: for each entry its path, rounded as the allocator
/// hands memory out, and its share of the nodes of the tree (measured: 187 bytes for 34 of path).
fn manifest_weight(manifest: &Manifest) -> u64 {
    manifest
        .entries
        .keys()
        .map(|path| (path.as_str().len().max(1) as u64).next_multiple_of(16) + 140)
        .sum()
}

/// Asked before every durable append, so that a server refuses a write whoever makes it.
struct AppendGuard(Box<Guard>);

type Guard = dyn Fn(&TxRecord) -> Result<()> + Send + Sync;

impl std::fmt::Debug for AppendGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AppendGuard")
    }
}

impl Store {
    /// Makes [`Store::append`] ask `guard` first. [`Store::append_unsynced`], which only builds copies
    /// and projects nobody can open yet, does not.
    pub fn guard_appends(
        &mut self,
        guard: impl Fn(&TxRecord) -> Result<()> + Send + Sync + 'static,
    ) {
        self.guard = Some(AppendGuard(Box::new(guard)));
    }

    /// Creates a new empty project `name` under `home`; `Conflict` if it already exists.
    pub fn create(home: &Path, name: &str) -> Result<Store> {
        Store::stage(home, name)?.publish()
    }

    /// Creates an empty project in a private staging directory that nothing lists or opens by name.
    ///
    /// Fill it (an import writes its first record here), then [`Store::publish`] it: the project
    /// appears under its name only complete. A crash leaves a staging directory that
    /// [`clean_staging`] removes. Two stagings of the same name never share a directory.
    pub fn stage(home: &Path, name: &str) -> Result<Store> {
        static STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        validate_name(name)?;
        refuse_case_sibling(&home.join("projects"), name)?;
        if project_dir(home, name).exists() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                format!("project {name} already exists"),
            ));
        }
        let projects = home.join("projects");
        std::fs::create_dir_all(&projects)?;
        let staging = projects.join(format!(
            ".{name}.{}-{}.stage",
            std::process::id(),
            STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match std::fs::remove_dir_all(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for sub in ["blobs", "log", "folders"] {
            std::fs::create_dir_all(staging.join(sub))?;
        }
        log::create(&staging.join("log").join("trunk.log"))?;
        let info = ProjectInfo {
            name: name.to_string(),
            created_unix_ms: now_ms(),
            format_version: FORMAT_VERSION,
            project_id: Some(random_uuid()?),
        };
        let json = serde_json::to_vec_pretty(&info)?;
        jig_fs::write_atomic(
            &staging.join("project.json"),
            &json,
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )?;
        for sub in ["blobs", "log", "folders"] {
            jig_fs::sync_dir(&staging.join(sub))?;
        }
        jig_fs::sync_dir(&staging)?;
        Store::open_dir(staging, name)
    }

    /// Moves a staged project to its final name and opens it; `Conflict` if the name is taken.
    /// The staging directory is removed when this fails.
    pub fn publish(self) -> Result<Store> {
        let name = self.info.name.clone();
        let staging = self.dir.clone();
        drop(self);
        let projects = staging
            .parent()
            .ok_or_else(|| JigError::internal("a staged project has no parent directory"))?
            .to_path_buf();
        let dest = projects.join(&name);
        // One publish at a time: two names that differ only in case must not both get through.
        static PUBLISHING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = PUBLISHING.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = refuse_case_sibling(&projects, &name) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        let moved = jig_fs::sync_dir(&staging)
            .and_then(|()| std::fs::rename(&staging, &dest))
            .and_then(|()| jig_fs::sync_dir(&projects));
        match moved {
            Ok(()) => Store::open_dir(dest, &name),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging);
                let taken = dest.exists();
                Err(if taken {
                    JigError::new(
                        ErrorCode::Conflict,
                        format!("project {name} already exists"),
                    )
                } else {
                    e.into()
                })
            }
        }
    }

    /// Opens project `name`, running recovery on its trunk log.
    ///
    /// `NotFound` if it does not exist, `Corrupt` if the log is damaged beyond a torn tail, `Busy`
    /// if another process has it open.
    pub fn open(home: &Path, name: &str) -> Result<Store> {
        validate_name(name)?;
        Store::open_dir(project_dir(home, name), name)
    }

    fn open_dir(dir: PathBuf, name: &str) -> Result<Store> {
        let raw = std::fs::read(dir.join("project.json")).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                JigError::not_found(format!("project {name} does not exist"))
            }
            _ => e.into(),
        })?;
        let info: ProjectInfo = serde_json::from_slice(&raw)
            .map_err(|e| JigError::corrupt(format!("project.json of {name}: {e}")))?;
        if !matches!(
            info.format_version,
            FORMAT_VERSION | FORMAT_VERSION_PACKS | FORMAT_VERSION_TRUNKS | FORMAT_VERSION_ZSTD
        ) {
            return Err(JigError::corrupt(format!(
                "project {name} has format version {}, expected {FORMAT_VERSION} to {FORMAT_VERSION_ZSTD}",
                info.format_version
            )));
        }
        let blobs = BlobStore::open(&dir.join("blobs"))?;
        let listed = pack::Listed::default();
        let log = log::TrunkLog::open(&dir.join("log").join("trunk.log"), |h, recent| {
            blobs.logged_listed(h, recent, &listed)
        })?;
        blobs.reset_tmp()?;
        let store = Store {
            root: dir.clone(),
            dir,
            trunk: jig_types::trunk::PRINCIPAL.to_string(),
            info,
            blobs: std::sync::Arc::new(blobs),
            log,
            guard: None,
            origin: Default::default(),
            manifest_reads: Default::default(),
            manifest_puts: Default::default(),
        };
        store.verify_tip()?;
        let mut store = store;
        if store.info.project_id.is_none() {
            store.info.project_id = Some(random_uuid()?);
            let file = store.dir.join("project.json");
            // Keeps the permissions the server may have tightened.
            let mode = jig_fs::os::mode_of(&std::fs::metadata(&file)?);
            jig_fs::write_atomic(
                &file,
                &serde_json::to_vec_pretty(&store.info)?,
                jig_fs::WriteOptions {
                    mode: mode & 0o777,
                    durable: true,
                },
            )?;
        }
        Ok(store)
    }

    /// The directory of this trunk (the project directory for the first one).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The project directory, where blobs and packs live whichever trunk this is.
    pub fn root_dir(&self) -> &Path {
        &self.root
    }

    /// The name of this trunk (`principal` for the first one).
    pub fn trunk(&self) -> &str {
        &self.trunk
    }

    /// Records in `project.json` that this project may hold packs (version 4), durably. Call it before
    /// the first pack is written; a no-op when already recorded.
    pub fn mark_packs_allowed(&self) -> Result<()> {
        let raw = std::fs::read(self.root.join("project.json"))?;
        let mut info: ProjectInfo = serde_json::from_slice(&raw)
            .map_err(|e| JigError::corrupt(format!("project.json: {e}")))?;
        if info.format_version >= FORMAT_VERSION_ZSTD {
            return Ok(());
        }
        info.format_version = FORMAT_VERSION_ZSTD;
        jig_fs::write_atomic(
            &self.root.join("project.json"),
            &serde_json::to_vec_pretty(&info)?,
            jig_fs::WriteOptions {
                mode: 0o644,
                durable: true,
            },
        )?;
        Ok(())
    }

    /// The directory holding folder cards (`folders/<id>.json`).
    pub fn folders_dir(&self) -> PathBuf {
        self.dir.join("folders")
    }

    /// The contents of `project.json`.
    pub fn info(&self) -> &ProjectInfo {
        &self.info
    }

    /// What recovery did when the project was opened.
    pub fn recovery(&self) -> Recovery {
        self.log.recovery()
    }

    /// The blob store.
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// The blob store as a shared handle (a trunk of the same project holds the same one).
    pub fn blobs_shared(&self) -> std::sync::Arc<BlobStore> {
        std::sync::Arc::clone(&self.blobs)
    }

    // ---- blobs and manifests ----

    /// Stores a regular file as a blob (clone-based) and returns its hash.
    pub fn put_file(&self, path: &Path) -> Result<Hash> {
        self.blobs.put_file(path)
    }

    /// Like [`Store::put_file`], also reporting whether the blob was new to the store.
    pub fn put_file_flagged(&self, path: &Path) -> Result<(Hash, bool)> {
        self.blobs.put_file_flagged(path)
    }

    /// Stores bytes as a blob and returns their hash.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<Hash> {
        self.blobs.put_bytes(bytes)
    }

    /// Validates a manifest and stores it, as its changes against the tip's; the result equals
    /// `manifest.hash()`.
    pub fn put_manifest(&self, manifest: &Manifest) -> Result<Hash> {
        manifest.validate()?;
        self.keep_manifest(manifest, None, false)
    }

    /// [`Store::put_manifest`] only when `name` is what `manifest` hashes to, hashing it once:
    /// `false`, with nothing checked or written, when it is another tree.
    pub fn put_manifest_named(&self, manifest: &Manifest, name: &Hash) -> Result<bool> {
        let named = manifest_name(manifest)?;
        if named.0 != *name {
            return Ok(false);
        }
        manifest.validate()?;
        let base = self.ready_to_keep(None)?;
        self.blobs.put_manifest_as(named, manifest, base, false)?;
        Ok(true)
    }

    /// Like [`Store::put_manifest`] for a tree that follows `previous`, a stored manifest that
    /// enters the trunk together with it.
    pub fn put_manifest_after(&self, previous: &Hash, manifest: &Manifest) -> Result<Hash> {
        manifest.validate()?;
        self.keep_manifest(manifest, Some((*previous, None)), false)
    }

    /// Like [`Store::put_manifest_after`] for who holds the tree of `previous`: it is not read again.
    pub fn put_manifest_over(
        &self,
        previous: &Hash,
        tree: &Manifest,
        manifest: &Manifest,
    ) -> Result<Hash> {
        debug_assert_eq!(*previous, tree.hash());
        manifest.validate()?;
        self.keep_manifest(manifest, Some((*previous, Some(tree))), false)
    }

    /// Starts the manifests of a history that follows `previous`, whose tree is `tree`.
    pub fn manifest_chain(
        &self,
        previous: Option<&Hash>,
        tree: &Manifest,
    ) -> Result<ManifestChain> {
        // A `jigd` that does not know manifest records must refuse the project from now on.
        self.mark_packs_allowed()?;
        let last = match previous {
            Some(hash) => Some((*hash, self.blobs.manifest_depth(hash)?)),
            None => None,
        };
        ManifestChain::new(last, tree)
    }

    /// Stores `tree`, which `changes` (in path order) make of the last link of `chain`, at the cost
    /// of the change and of hashing it. The caller has checked what changed, and ends with
    /// [`Store::close_chain`].
    pub fn put_in_chain(
        &self,
        chain: &mut ManifestChain,
        tree: &Manifest,
        changes: &[jig_types::Change],
    ) -> Result<Hash> {
        self.blobs.put_link(chain, tree, changes)
    }

    /// The whole check, once, of the tree a chain ends in: it is valid, and what was stored for the
    /// last link rebuilds it, byte for byte.
    pub fn close_chain(&self, chain: &ManifestChain, tree: &Manifest) -> Result<()> {
        tree.validate()?;
        let Some((hash, _)) = chain.last else {
            return Ok(());
        };
        let kept = self.read_manifest(&hash)?;
        if kept != *tree || manifest_name(tree)?.0 != hash {
            return Err(JigError::corrupt(format!(
                "manifest {hash} does not keep the tree it was written for"
            )));
        }
        Ok(())
    }

    fn keep_manifest(
        &self,
        manifest: &Manifest,
        previous: Option<(Hash, Option<&Manifest>)>,
        charged: bool,
    ) -> Result<Hash> {
        let base = self.ready_to_keep(previous)?;
        self.blobs.put_manifest(manifest, base, charged)
    }

    /// What has to happen before a whole tree is stored; returns what it is kept against:
    /// `previous`, or the tip's manifest.
    fn ready_to_keep<'a>(
        &self,
        previous: Option<(Hash, Option<&'a Manifest>)>,
    ) -> Result<Option<(Hash, Option<&'a Manifest>)>> {
        // A `jigd` that does not know manifest records must refuse the project from now on.
        self.manifest_puts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.mark_packs_allowed()?;
        Ok(match previous {
            Some(base) => Some(base),
            None if self.tip().0 > 0 => Some((self.record_head(self.tip())?.manifest, None)),
            None => None,
        })
    }

    /// How many whole trees have been handed over to be stored: each one is validated, serialised
    /// and hashed, so tests use it to pin what a request costs.
    pub fn manifest_puts(&self) -> u64 {
        self.manifest_puts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Keeps `tree` parsed for [`Store::manifest_shared`], so that it is not rebuilt from its
    /// records. The caller stored it, and `hash` is its name.
    pub fn remember_manifest(&self, hash: &Hash, tree: std::sync::Arc<Manifest>) {
        debug_assert_eq!(*hash, tree.hash());
        let weight = manifest_weight(&tree);
        MANIFESTS.insert((self.root.clone(), *hash), tree, weight);
    }

    /// Takes a manifest record a client built ([`manifest_record`]): rebuilds its tree over its
    /// base, which must be stored already, checks it is `hash` and keeps the record as it came,
    /// counted against the ceiling.
    pub fn put_manifest_record(
        &self,
        hash: &Hash,
        record: &[u8],
    ) -> Result<std::sync::Arc<Manifest>> {
        self.mark_packs_allowed()?;
        let tree = self.blobs.put_record(hash, record, true)?;
        let key = (self.root.clone(), *hash);
        MANIFESTS.insert(key, std::sync::Arc::clone(&tree), manifest_weight(&tree));
        Ok(tree)
    }

    /// Drops the parsed tree of `hash` from the process cache: for what walks a whole history and
    /// will not read it again.
    pub fn forget_manifest(&self, hash: &Hash) {
        MANIFESTS.remove(&(self.root.clone(), *hash));
    }

    /// The depth of the record of the manifest `hash` (0 when kept whole): what a client needs,
    /// with its tree, to write records that follow it.
    pub fn manifest_depth(&self, hash: &Hash) -> Result<u8> {
        self.blobs.manifest_depth(hash)
    }

    /// The entry at `path` in the manifest `hash`, reading only the records down to the first that
    /// names it: each is checked against its own checksum, not the manifest against its hash.
    pub fn manifest_entry(&self, hash: &Hash, path: &RelPath) -> Result<Option<Entry>> {
        self.blobs.manifest_entry(hash, path)
    }

    /// Like [`Store::put_manifest`], counted against the ceiling like content: for what brings in a
    /// whole history or tree, where the manifests can weigh more than the files.
    pub fn put_manifest_charged(&self, manifest: &Manifest) -> Result<Hash> {
        manifest.validate()?;
        self.keep_manifest(manifest, None, true)
    }

    /// Like [`Store::put_manifest`] for a manifest the caller just built through a validating
    /// constructor (a scan does): it does not validate again.
    pub fn put_manifest_valid(&self, manifest: &Manifest) -> Result<Hash> {
        self.keep_manifest(manifest, None, false)
    }

    /// Whether a blob exists.
    pub fn contains(&self, hash: &Hash) -> bool {
        self.blobs.contains(hash)
    }

    /// The path of a blob (may not exist); read-only, never write to it.
    pub fn get_path(&self, hash: &Hash) -> PathBuf {
        self.blobs.get_path(hash)
    }

    /// Writes a blob to a new file `dest`, returning the blob's modification time in nanoseconds.
    pub fn copy_blob_to(&self, hash: &Hash, dest: &Path) -> Result<i64> {
        self.blobs.copy_to(hash, dest)
    }

    /// A path from which the blob can be read as a file (see [`BlobStore::readable_path`]).
    pub fn readable_path(&self, hash: &Hash) -> Result<PathBuf> {
        self.blobs.readable_path(hash)
    }

    /// The file of the blob, when it is loose and whole.
    pub fn loose_path(&self, hash: &Hash) -> Result<Option<PathBuf>> {
        self.blobs.loose_path(hash)
    }

    /// Reads a blob; `NotFound` if absent.
    pub fn read(&self, hash: &Hash) -> Result<Vec<u8>> {
        self.blobs.read(hash)
    }

    /// Reads and verifies a manifest blob.
    pub fn read_manifest(&self, hash: &Hash) -> Result<Manifest> {
        self.manifest_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some((tree, _)) = self.blobs.rebuild_manifest(hash)? {
            return Ok(std::sync::Arc::unwrap_or_clone(tree));
        }
        Manifest::from_bytes(&self.blobs.read_verified(hash)?)
    }

    /// How many times [`Store::read_manifest`] has been called: each one reads, hashes and parses a
    /// whole tree, so tests use it to pin what a request costs.
    pub fn manifest_reads(&self) -> u64 {
        self.manifest_reads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Like [`Store::read_manifest`], shared with whoever else reads the same one and parsed once
    /// while it stays in the cache. For readers: what changes the tree takes its own copy.
    pub fn manifest_shared(&self, hash: &Hash) -> Result<std::sync::Arc<Manifest>> {
        let key = (self.root.clone(), *hash);
        if let Some(kept) = MANIFESTS.get(&key) {
            if self.blobs.contains(hash) {
                return Ok(kept);
            }
            MANIFESTS.remove(&key);
        }
        self.manifest_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let read = match self.blobs.rebuild_manifest(hash)? {
            Some((tree, _)) => tree,
            None => std::sync::Arc::new(Manifest::from_bytes(&self.blobs.read_verified(hash)?)?),
        };
        MANIFESTS.insert(key, std::sync::Arc::clone(&read), manifest_weight(&read));
        Ok(read)
    }

    /// [`Store::manifest`], shared as [`Store::manifest_shared`].
    pub fn manifest_at(&self, id: TxId) -> Result<std::sync::Arc<Manifest>> {
        if id.0 == 0 {
            return Ok(Default::default());
        }
        self.manifest_shared(&self.record_head(id)?.manifest)
    }

    /// Whether the blob exists and has `size` bytes (see [`BlobStore::has_content`]).
    pub fn has_content(&self, hash: &Hash, size: u64) -> bool {
        self.blobs.has_content(hash, size)
    }

    /// Makes every blob published before the call durable. Whoever stores the blobs a record or a
    /// card refers to must call it before writing that record or card: [`Store::append`] does not.
    pub fn sync_blobs(&self) -> Result<()> {
        self.blobs.sync()
    }

    /// Recovery check of the tip: its manifest must hash to its name and every content it lists must
    /// be stored with the right length (`Corrupt` otherwise). Older manifests are verified when read.
    fn verify_tip(&self) -> Result<()> {
        let tip = self.tip();
        if tip.0 == 0 {
            return Ok(());
        }
        let record = self.record(tip)?;
        // From disk, not from the cache: this is the check that the file is sound.
        let manifest = self.read_manifest(&record.manifest).map_err(|e| {
            JigError::corrupt(format!(
                "the manifest of {tip} cannot be read: {}",
                e.message
            ))
        })?;
        for (path, entry) in &manifest.entries {
            if !self.blobs.has_content(&entry.hash, entry.size) {
                return Err(JigError::corrupt(format!(
                    "the content of {path} in {tip} is missing or truncated"
                )));
            }
        }
        let counted = self.counted(&manifest)?;
        self.blobs.set_trunk_entries(&self.trunk, counted);
        let weight = manifest_weight(&manifest);
        let key = (self.root.clone(), record.manifest);
        MANIFESTS.insert(key, std::sync::Arc::new(manifest), weight);
        Ok(())
    }

    // ---- trunk ----

    /// Whether reverting `of` undoes a change, rather than bringing a reverted one back: an even
    /// number of reversions lies under `of`.
    pub fn reverting_undoes(&self, of: TxId) -> Result<bool> {
        self.undoes_after(of, &[])
    }

    /// [`Store::reverting_undoes`] when `earlier` enter before the change that asks: they are read
    /// from there, not from the log, which does not have them yet.
    fn undoes_after(&self, of: TxId, earlier: &[TxRecord]) -> Result<bool> {
        let (mut at, mut undoes) = (of, true);
        loop {
            let kind = match earlier.iter().rev().find(|r| r.id == at) {
                Some(record) => record.kind,
                None => self.record_head(at)?.kind,
            };
            let jig_types::TxKind::Revert { of } = kind else {
                return Ok(undoes);
            };
            // A change only reverts an earlier one.
            if of >= at {
                return Ok(undoes);
            }
            (at, undoes) = (of, !undoes);
        }
    }

    fn origin(&self) -> Result<&[u128]> {
        if let Some(origin) = self.origin.get() {
            return Ok(origin);
        }
        let read = self.manifest_at(TxId(1))?;
        let mut paths: Vec<u128> = read.entries.keys().map(path_key).collect();
        paths.sort_unstable();
        Ok(self.origin.get_or_init(|| paths.into_boxed_slice()))
    }

    /// What `tree` as the tip of this trunk counts against `[quota]`: all of it for `principal`, the
    /// paths its origin did not have for another trunk.
    fn counted(&self, tree: &Manifest) -> Result<u64> {
        if self.is_principal() {
            return Ok(tree.len() as u64);
        }
        let origin = self.origin()?;
        Ok(tree
            .entries
            .keys()
            .filter(|path| origin.binary_search(&path_key(path)).is_err())
            .count() as u64)
    }

    /// [`Store::counted`] after `changes`, from what the trunk counts now.
    fn counted_after(&self, changes: &[jig_types::Change]) -> Result<u64> {
        let held = self.blobs.trunk_entries(&self.trunk);
        if self.is_principal() {
            return Ok(entries_after(held, changes));
        }
        let origin = self.origin()?;
        let new: Vec<_> = changes
            .iter()
            .filter(|c| origin.binary_search(&path_key(&c.path)).is_err())
            .cloned()
            .collect();
        Ok(entries_after(held, &new))
    }

    /// `QuotaExceeded` when the project cannot hold what `changes` would add to this trunk.
    pub fn check_new_entries(&self, changes: &[jig_types::Change]) -> Result<()> {
        let added = self
            .counted_after(changes)?
            .saturating_sub(self.blobs.trunk_entries(&self.trunk));
        self.blobs.check_growth(added)
    }

    /// Like [`Store::check_new_entries`] for a tree that would be the next tip.
    pub fn check_new_tree(&self, next: &Manifest) -> Result<()> {
        let added = self
            .counted(next)?
            .saturating_sub(self.blobs.trunk_entries(&self.trunk));
        self.blobs.check_growth(added)
    }

    /// The id of the last record (`@0` for an empty project).
    pub fn tip(&self) -> TxId {
        self.log.tip()
    }

    /// Appends the next record durably: write it and `F_FULLFSYNC` the log.
    ///
    /// The caller must have made the record's blobs durable with [`Store::sync_blobs`] first; this
    /// does not flush them (it would flush other threads' blobs inside the critical section).
    /// Requires `record.id == tip + 1`, `record.parent == tip` (else `Conflict`) and that the manifest
    /// blob exists (else `NotFound`). When it returns `Ok`, the transaction survives a power cut.
    pub fn append(&self, record: &TxRecord) -> Result<()> {
        if !self.blobs.contains(&record.manifest) {
            return Err(JigError::not_found(format!(
                "manifest blob {} does not exist",
                record.manifest
            )));
        }
        // Every change enters here; what only copies history uses `append_unsynced`.
        if let Some(guard) = &self.guard {
            (guard.0)(record)?;
        }
        if record.id.0 == self.tip().0 + 1 {
            let next = self.manifest_shared(&record.manifest)?;
            self.check_new_names(&next, self.tip())?;
        }
        let entries = self.entries_after(record, &[])?;
        self.log.append(record)?;
        self.blobs.set_trunk_entries(&self.trunk, entries);
        Ok(())
    }

    /// [`Store::append`] of consecutive records that enter all together or not at all, also when
    /// the process dies midway.
    pub fn append_all(&self, records: &[TxRecord]) -> Result<()> {
        let held = self.blobs.trunk_entries(&self.trunk);
        let appended = self
            .admit_all(records, false)
            .and_then(|()| self.log.append_all(records));
        if appended.is_err() {
            self.blobs.set_trunk_entries(&self.trunk, held);
        }
        appended
    }

    /// [`Store::append_all`] for a history whose caller held each tree against the one before:
    /// the trees are not read again, so it costs the same however long the history is.
    pub fn append_history(&self, records: &[TxRecord]) -> Result<()> {
        let held = self.blobs.trunk_entries(&self.trunk);
        let appended = self
            .admit_all(records, true)
            .and_then(|()| self.log.append_all(records));
        if appended.is_err() {
            self.blobs.set_trunk_entries(&self.trunk, held);
        }
        appended
    }

    /// Puts `records` (ids from 1) in the place of the trunk of a project that holds nothing: at
    /// most one record and an empty tree. All of them or none, with the checks of
    /// [`Store::append_history`]; their manifests and contents are already stored and flushed.
    pub fn replace_initial(&self, records: &[TxRecord]) -> Result<()> {
        let tip = self.tip();
        if tip.0 > 1 || !self.manifest(tip)?.is_empty() {
            return Err(JigError::new(
                jig_types::ErrorCode::Conflict,
                format!("only an empty project takes a whole history, and its tip is {tip}"),
            ));
        }
        if records.is_empty() {
            return Err(JigError::invalid("there is no record to put in its place"));
        }
        let held = self.blobs.trunk_entries(&self.trunk);
        let replaced = self
            .admit_all(records, true)
            .and_then(|()| self.log.replace(records));
        if replaced.is_err() {
            self.blobs.set_trunk_entries(&self.trunk, held);
        }
        replaced
    }

    /// Puts `records` (ids from 1 to the tip) in the place of the trunk's log, all of them or
    /// none: a copy of a server's trunk filling in the history, or taking it out again. The tip does
    /// not move and nothing is judged: the server accepted these changes. Their manifests are
    /// already stored and flushed, and nobody else appends meanwhile.
    pub fn replace_history(&self, records: &[TxRecord]) -> Result<()> {
        let tip = self.tip();
        if records.len() as u64 != tip.0 {
            return Err(JigError::new(
                jig_types::ErrorCode::Conflict,
                format!(
                    "{} records do not replace a log whose tip is {tip}",
                    records.len()
                ),
            ));
        }
        if let Some(lost) = records.iter().find(|r| !self.blobs.contains(&r.manifest)) {
            return Err(JigError::not_found(format!(
                "manifest blob {} does not exist",
                lost.manifest
            )));
        }
        self.log.replace(records)
    }

    /// The checks of [`Store::append`] for each record, counting what the ones before it add.
    fn admit_all(&self, records: &[TxRecord], names_checked: bool) -> Result<()> {
        let mut before: Option<std::sync::Arc<Manifest>> = None;
        for (at, record) in records.iter().enumerate() {
            if !self.blobs.contains(&record.manifest) {
                return Err(JigError::not_found(format!(
                    "manifest blob {} does not exist",
                    record.manifest
                )));
            }
            if let Some(guard) = &self.guard {
                (guard.0)(record)?;
            }
            if !names_checked {
                let previous = match before.take() {
                    Some(previous) => previous,
                    None => self.manifest_at(self.tip())?,
                };
                let next = self.manifest_shared(&record.manifest)?;
                if next.has_questionable_names() {
                    next.check_new_names(&previous)?;
                }
                before = Some(next);
            }
            let entries = self.entries_after(record, &records[..at])?;
            self.blobs.set_trunk_entries(&self.trunk, entries);
        }
        Ok(())
    }

    /// [`Store::append`] of the consecutive changes of one group with a single flush. Each is asked
    /// what `append` asks, inside what `enter` gives for it; at the first refusal that one and those
    /// after it stay out, and those before it go in. The tip moves only once they are on disk, and a
    /// process that dies midway keeps none. `before` is the tree at the tip and `trees[i]` the one
    /// `records[i]` leaves, so none of them is read again. Returns how many entered and why the
    /// next one did not.
    pub fn append_prefix<G>(
        &self,
        records: &[TxRecord],
        before: &Manifest,
        trees: &[std::sync::Arc<Manifest>],
        enter: impl Fn(usize) -> G,
    ) -> (usize, Option<JigError>) {
        let held = self.blobs.trunk_entries(&self.trunk);
        let (mut admitted, mut refused) = (0, None);
        for (at, (record, tree)) in records.iter().zip(trees).enumerate() {
            let _inside = enter(at);
            let previous: &Manifest = match at {
                0 => before,
                _ => &trees[at - 1],
            };
            match self.admit(&records[..at], record, previous, tree) {
                Ok(()) => admitted += 1,
                Err(e) => {
                    refused = Some(e);
                    break;
                }
            }
        }
        if admitted > 0
            && let Err(e) = self.log.append_all(&records[..admitted])
        {
            self.blobs.set_trunk_entries(&self.trunk, held);
            return (0, Some(e));
        }
        (admitted, refused)
    }

    /// What `append` asks of `record` before writing it, after the `earlier` ones of its group.
    fn admit(
        &self,
        earlier: &[TxRecord],
        record: &TxRecord,
        previous: &Manifest,
        tree: &Manifest,
    ) -> Result<()> {
        if !self.blobs.contains(&record.manifest) {
            return Err(JigError::not_found(format!(
                "manifest blob {} does not exist",
                record.manifest
            )));
        }
        if let Some(guard) = &self.guard {
            (guard.0)(record)?;
        }
        tree.check_new_names(previous)?;
        let entries = self.entries_after(record, earlier)?;
        self.blobs.set_trunk_entries(&self.trunk, entries);
        Ok(())
    }

    /// What the trunk counts once `record` enters; refused when the project cannot hold what it
    /// adds. A reversion that undoes a change always enters, also when it is what crosses a limit:
    /// nobody is left with a broken change for lack of quota. One that puts a reverted change back is
    /// an addition like any other.
    fn entries_after(&self, record: &TxRecord, earlier: &[TxRecord]) -> Result<u64> {
        let held = self.blobs.trunk_entries(&self.trunk);
        let after = self.counted_after(&record.changes)?;
        let undo = match record.kind {
            jig_types::TxKind::Revert { of } => {
                record.by_verifier || self.undoes_after(of, earlier)?
            }
            _ => false,
        };
        if !undo {
            self.blobs.check_growth(after.saturating_sub(held))?;
        }
        Ok(after)
    }

    /// Refuses a tree to enter after `before` that adds a second spelling of a name, or a path too
    /// long for a disk.
    pub fn check_new_names(&self, next: &Manifest, before: TxId) -> Result<()> {
        // With the tree before at hand only the names it did not hold are looked at.
        if before.0 > 0
            && let Ok(head) = self.record_head(before)
            && let Some(held) = MANIFESTS.get(&(self.root.clone(), head.manifest))
        {
            return next.check_new_names(&held);
        }
        if !next.has_questionable_names() {
            return Ok(());
        }
        next.check_new_names(&*self.manifest_at(before)?)
    }

    /// Like [`Store::append`] but without flushing the log: for building a project nobody can open yet
    /// (an import in staging), which then calls [`Store::sync_log`] once before publishing. A crash in
    /// between loses only the staging directory.
    pub fn append_unsynced(&self, record: &TxRecord) -> Result<()> {
        if !self.blobs.contains(&record.manifest) {
            return Err(JigError::not_found(format!(
                "manifest blob {} does not exist",
                record.manifest
            )));
        }
        let entries = self.entries_after(record, &[])?;
        self.log.append_with(record, false)?;
        self.blobs.set_trunk_entries(&self.trunk, entries);
        Ok(())
    }

    /// [`Store::append_unsynced`] for a run of records, written in one go: the same bytes on disk.
    /// Nothing is written if one of them is refused. [`Store::sync_log`] flushes them.
    pub fn append_run_unsynced(&self, records: &[TxRecord]) -> Result<()> {
        let held = self.blobs.trunk_entries(&self.trunk);
        let appended = self
            .admit_run(records)
            .and_then(|()| self.log.append_run_unsynced(records));
        if appended.is_err() {
            self.blobs.set_trunk_entries(&self.trunk, held);
        }
        appended
    }

    /// The checks of [`Store::append_unsynced`] for each record of a run.
    fn admit_run(&self, records: &[TxRecord]) -> Result<()> {
        let mut found = None;
        for (at, record) in records.iter().enumerate() {
            // A run that names one manifest has it looked for once.
            if found != Some(record.manifest) {
                if !self.blobs.contains(&record.manifest) {
                    return Err(JigError::not_found(format!(
                        "manifest blob {} does not exist",
                        record.manifest
                    )));
                }
                found = Some(record.manifest);
            }
            let entries = self.entries_after(record, &records[..at])?;
            self.blobs.set_trunk_entries(&self.trunk, entries);
        }
        Ok(())
    }

    /// Flushes the records written with [`Store::append_unsynced`].
    pub fn sync_log(&self) -> Result<()> {
        self.log.sync()
    }

    /// The record with this id; `NotFound` outside `1..=tip`.
    pub fn record(&self, id: TxId) -> Result<TxRecord> {
        self.log.record(id)
    }

    /// The manifest, time and kind of record `id`, without parsing its changes.
    pub fn record_head(&self, id: TxId) -> Result<TxHead> {
        self.log.head(id)
    }

    /// What a history search filters record `id` by, kept in memory once read.
    pub fn record_about(&self, id: TxId) -> Result<std::sync::Arc<TxAbout>> {
        self.log.about(id)
    }

    /// How many times [`Store::record_about`] had to read the disk.
    pub fn about_reads(&self) -> u64 {
        self.log.about_reads()
    }

    /// How many whole records have been parsed (tests use it to pin what a request costs).
    pub fn record_reads(&self) -> u64 {
        self.log.record_reads()
    }

    /// Record `id` whose `changes` hold only the paths `pick` accepts, which is asked about every
    /// one: what a listing reads, so that a change of a whole tree is not built to say one path.
    pub fn record_picked(&self, id: TxId, pick: impl FnMut(&str) -> bool) -> Result<TxRecord> {
        self.log.picked(id, pick)
    }

    /// Records whose ids fall in `range`, clamped to `1..=tip`, in order.
    pub fn records(&self, range: impl RangeBounds<u64>) -> Result<Vec<TxRecord>> {
        self.log.records(range)
    }

    /// Which paths the records of `range` touched, by whom and what they link to, clamped and in
    /// order as [`Store::records`].
    pub fn records_touched(&self, range: impl RangeBounds<u64>) -> Result<Vec<TxTouched>> {
        self.log.touched(range)
    }

    /// [`Store::records_touched`] handed over one at a time, without holding the whole range.
    pub fn records_touched_each(
        &self,
        range: impl RangeBounds<u64>,
        each: impl FnMut(TxTouched),
    ) -> Result<()> {
        self.log.touched_each(range, each)
    }

    /// How many records [`Store::records_touched_each`] has read (tests).
    pub fn record_touched_reads(&self) -> u64 {
        self.log.touched_reads()
    }

    /// The manifest after transaction `id`; the empty manifest for `@0`.
    pub fn manifest(&self, id: TxId) -> Result<Manifest> {
        if id.0 == 0 {
            return Ok(Manifest::new());
        }
        self.read_manifest(&self.record_head(id)?.manifest)
    }

    /// The manifest at the current tip, together with the tip it belongs to.
    pub fn tip_manifest(&self) -> Result<(TxId, Manifest)> {
        let tip = self.tip();
        Ok((tip, self.manifest(tip)?))
    }

    /// [`Store::tip_manifest`], shared as [`Store::manifest_shared`].
    pub fn tip_manifest_shared(&self) -> Result<(TxId, std::sync::Arc<Manifest>)> {
        let tip = self.tip();
        Ok((tip, self.manifest_at(tip)?))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tests_support {
    pub(crate) use crate::tests::{append_n, log_path, record_for, setup};
}

#[cfg(test)]
mod trunk_tests;

#[cfg(test)]
mod copy_tests;

#[cfg(test)]
mod manifest_tests;

#[cfg(test)]
mod pack_tests;

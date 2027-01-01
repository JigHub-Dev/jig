//! One open project and the context of one locked working folder.

// lang:begin

use jig_types::{msg, tr};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, TryLockError, Weak};
use std::time::Duration;

use jig_fs::{WriteOptions, write_atomic};
use jig_scan::{ApplyOptions, ApplyOutcome, StatCache, TreeRules, apply_with, ignored_among};
use jig_store::Store;
use jig_types::{ErrorCode, Hash, JigError, Manifest, PhotoId, RelPath, TxId};
use serde::{Deserialize, Serialize};

use crate::batch::{BATCH_ID, Batcher};
use crate::card::{FolderCard, FolderState, MarkedFile, PendingApply};
use crate::config::ProjectConfig;
use crate::run::{CommandOutcome, ExecPermit, PID_DIR, RunSpec, reap_leftovers};
use crate::util::{Result, lock, now_ms, valid_folder_id};

/// Server-side settings of a project that are not part of the trunk (`server.json`).
#[derive(Debug, Default, Serialize, Deserialize)]
struct ProjectSettings {
    #[serde(default)]
    template: Option<String>,
    /// Anyone may read the project over the network without a token (P11). Private when absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    public: bool,
    /// The hosting server says the project is public (its readers come through its own door):
    /// it opens no reading, it only counts for the `public_secret` warning.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    public_project: bool,
    /// The most bytes the project may take; no limit when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<u64>,
    /// The identity that created or imported the project, as its transport verified it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    /// Whose runners work for the project: an opaque id. Without one the project is a group of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    /// How many times the group changed: runners start empty after each.
    #[serde(default, skip_serializing_if = "is_zero")]
    group_generation: u64,
    /// The `iss` of the token that vouched for `owner` (never the configuration's label); absent in
    /// projects from before it was recorded and in those made on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_issuer: Option<String>,
    /// The `client_id` of that token (empty if it had none). It only picks which
    /// `[[net.limits.identity]]` applies: it is not part of who the owner is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_client: Option<String>,
    /// The verified organization of the owner when it made the project, for `[net.limits]` only:
    /// unlike `group` it gives nobody's runners anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_org: Option<String>,
    /// `en` for a project created by a request in English: the language of its agent kit while
    /// `jig.toml` names none. Absent in every other project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kit_language: Option<String>,
}

/// Who made a project. Two issuers may both know a `sub`: they are different identities.
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    pub sub: String,
    pub issuer: Option<String>,
    /// With which client it was made.
    pub client: Option<String>,
    /// Its verified organization then.
    pub org: Option<String>,
}

impl Owner {
    /// The same identity, whatever client it used.
    pub(crate) fn is(&self, other: &Owner) -> bool {
        self.sub == other.sub && self.issuer == other.issuer
    }

    /// Who a request comes from, as its transport said it.
    pub(crate) fn of(args: &crate::util::Args<'_>) -> Option<Owner> {
        Some(Owner {
            sub: args.0["caller"]["id"].as_str()?.to_string(),
            issuer: args.0["owner_issuer"].as_str().map(str::to_string),
            client: args.0["owner_client"].as_str().map(str::to_string),
            org: crate::organization::creator_organization(&args.0["caller"]),
        })
    }
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Records who made a project that is not published yet, and the quota it starts with.
pub(crate) fn init_settings(
    store_dir: &Path,
    owner: Option<Owner>,
    group: Option<String>,
    quota_bytes: Option<u64>,
) -> Result<()> {
    if owner.is_none() && group.is_none() && quota_bytes.is_none() {
        return Ok(());
    }
    update_settings(store_dir, |settings| {
        (settings.owner, settings.owner_issuer) = (None, None);
        (settings.owner_client, settings.owner_org) = (None, None);
        if let Some(o) = owner {
            (settings.owner, settings.owner_issuer) = (Some(o.sub), o.issuer);
            (settings.owner_client, settings.owner_org) = (o.client, o.org);
        }
        // Only when there is one: what says whose the project is never erases the other.
        if group.is_some() {
            settings.group = group;
        }
        settings.quota_bytes = quota_bytes;
    })
}

/// Records, for a project being created by a request in English, the language of its agent kit.
pub(crate) fn init_kit_language(store_dir: &Path) -> Result<()> {
    if jig_types::lang::current() != jig_types::lang::Lang::En {
        return Ok(());
    }
    update_settings(store_dir, |settings| {
        settings.kit_language = Some("en".to_string());
    })
}

/// Sets, or removes, the group of the project stored in `store_dir`.
pub(crate) fn set_group(store_dir: &Path, group: Option<String>) -> Result<()> {
    update_settings(store_dir, |settings| {
        if settings.group != group {
            settings.group = group;
            settings.group_generation += 1;
        }
    })
}

/// How many times the group of the project stored in `store_dir` changed.
pub(crate) fn group_generation(store_dir: &Path) -> Result<u64> {
    Ok(read_settings(store_dir)?.group_generation)
}

/// The group recorded for the project stored in `store_dir`.
pub(crate) fn group_of(store_dir: &Path) -> Result<Option<String>> {
    Ok(read_settings(store_dir)?.group)
}

/// The owner recorded for the project stored in `store_dir`.
pub(crate) fn owner_of(store_dir: &Path) -> Result<Option<Owner>> {
    let settings = read_settings(store_dir)?;
    let (issuer, client) = (settings.owner_issuer, settings.owner_client);
    let org = settings.owner_org;
    Ok(settings.owner.map(|sub| Owner {
        sub,
        issuer,
        client,
        org,
    }))
}

/// `server.json` of the project stored in `store_dir`; the default settings when there is none.
fn read_settings(store_dir: &Path) -> Result<ProjectSettings> {
    match std::fs::read(store_dir.join("server.json")) {
        Ok(raw) => {
            serde_json::from_slice(&raw).map_err(|e| JigError::corrupt(format!("server.json: {e}")))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProjectSettings::default()),
        Err(e) => Err(e.into()),
    }
}

fn write_settings(store_dir: &Path, settings: &ProjectSettings) -> Result<()> {
    write_atomic(
        &store_dir.join("server.json"),
        &serde_json::to_vec_pretty(settings)?,
        WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    Ok(())
}

/// What every [`Project`] of one store shares about `server.json`.
#[derive(Debug, Default)]
pub(crate) struct SettingsCell {
    /// Held over every write of the file, with the read that precedes it.
    pub(crate) write: Mutex<()>,
    /// `public` as the file has it.
    public: AtomicBool,
}

/// The cell of the project stored in `store_dir`. One per directory in this process, which is enough:
/// `jigd.lock` keeps a second server out of the home.
fn settings_cell(store_dir: &Path) -> Arc<SettingsCell> {
    static CELLS: LazyLock<Mutex<HashMap<PathBuf, Weak<SettingsCell>>>> =
        LazyLock::new(Mutex::default);
    let key = jig_fs::canonicalize(store_dir).unwrap_or_else(|_| store_dir.to_path_buf());
    let mut cells = lock(&CELLS);
    if let Some(cell) = cells.get(&key).and_then(Weak::upgrade) {
        return cell;
    }
    cells.retain(|_, cell| cell.strong_count() > 0);
    let cell = Arc::new(SettingsCell::default());
    cells.insert(key, Arc::downgrade(&cell));
    cell
}

/// The only way to change `server.json`: reads it, lets `change` edit it and writes it durably, all
/// under the store's lock. Memory follows the file before the lock is released.
fn update_settings(store_dir: &Path, change: impl FnOnce(&mut ProjectSettings)) -> Result<()> {
    let cell = settings_cell(store_dir);
    let _write = lock(&cell.write);
    let mut settings = read_settings(store_dir)?;
    change(&mut settings);
    let written = write_settings(store_dir, &settings);
    // A failed write may or may not have replaced the file: ask it.
    let public = match written {
        Ok(()) => settings.public,
        Err(_) => read_settings(store_dir).is_ok_and(|s| s.public),
    };
    cell.public.store(public, Ordering::Release);
    written
}

/// Registers `dir` as the template for new folders of the project stored in `store_dir`.
pub(crate) fn write_template(store_dir: &Path, dir: &Path) -> Result<()> {
    update_settings(store_dir, |settings| {
        settings.template = Some(dir.to_string_lossy().into_owned());
    })
}

/// In-memory state of one folder, guarded by the folder lock.
#[derive(Debug, Default)]
pub struct FolderRuntime {
    cache: Option<StatCache>,
    /// When a command last ran in this folder or a tree was written into it (the verifier's and the
    /// batch's).
    used: Option<std::time::SystemTime>,
}

#[cfg(test)]
thread_local! {
    /// How many times [`FolderCtx::scan`] ran in this thread: each one stats every file of a folder.
    static SCANS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many writes into a folder ran in this thread ([`FolderCtx::rebase_apply`] and the like).
    pub(crate) static REBASES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Manifests of a write that the caller already stored, by hash: they are not serialised, hashed
/// and checked again to learn a name that is known.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StoredAs {
    /// The hash of the manifest the folder holds.
    pub from: Option<Hash>,
    /// The hash of the manifest it is brought to.
    pub to: Option<Hash>,
}

/// The stat cache on disk only spares reading again what did not change since it was written, once
/// it is out of memory (a restart, an idle release). So it is written when that many of its entries
/// changed, when it has no file yet, when the folder is released and when the server stops.
const CACHE_REWRITE_AFTER: usize = 64;

/// Whether `cache` differs enough from its file to be written now (see [`CACHE_REWRITE_AFTER`]).
fn worth_writing(cache: &StatCache, path: &Path) -> bool {
    cache.is_dirty() && (cache.unsaved() >= CACHE_REWRITE_AFTER || !path.exists())
}

/// One photo of the trunk: its tip, the tip's manifest and the configuration it holds.
pub type TipState = (TxId, Arc<Manifest>, ProjectConfig);

/// Drafts by the hashes of the base and the photo they were worked out from.
pub(crate) type Drafts = HashMap<(Hash, Hash), Arc<Vec<jig_types::Change>>>;

/// An open project: its store, its locks and its folders.
#[derive(Debug)]
pub struct Project {
    /// Project name.
    pub name: String,
    /// The jig home directory.
    pub home: PathBuf,
    /// Default parent of the folders roots.
    pub work_default: PathBuf,
    /// Blobs, manifests and the trunk log.
    pub store: Store,
    /// The short critical section that appends to the trunk.
    pub(crate) commit: Mutex<()>,
    /// Serializes the choice of a folder in `start` (reservations only; the slow work runs outside).
    pub(crate) alloc: Mutex<()>,
    /// How many times a `land` is planned before it gives up with `Busy` because the trunk kept moving.
    pub(crate) replan_limit: AtomicUsize,
    /// The `land`s waiting to enter together (contract F2 §B).
    pub(crate) batcher: Batcher,
    /// The conflict resolvers running now (contract F3 §A.10).
    pub(crate) resolver: crate::resolve::ResolverRuntime,
    /// What F4 adds: the gate `gc` closes and the verifier's state.
    pub(crate) ext: crate::verify::Ext,
    /// The rich cards of changes (contract F6).
    pub(crate) dossier: crate::dossier::DossierState,
    /// Search by meaning (contract F10).
    pub(crate) search: crate::search::SearchState,
    /// The tree of the tip new folders are cloned from.
    pub(crate) trees: crate::tree_cache::TreeCache,
    /// `(tip, bytes of its files)`, for `usage`.
    pub(crate) tip_size: Mutex<Option<(u64, u64)>>,
    /// The configuration of the tip, by the hash of its manifest.
    tip_cfg: Mutex<Option<(Hash, ProjectConfig)>>,
    /// The `recent` of the board at the tip it was made from.
    pub(crate) recent: Mutex<Option<(TxId, serde_json::Value)>>,
    /// The most new content one `land` may bring (`[intake]` of `jigd.toml`).
    pub(crate) land_max: AtomicU64,
    /// The bounds of the trees and commits a `git_push` may bring (`[intake]` of `jigd.toml`).
    pub(crate) tree_caps: crate::usage::TreeCaps,
    /// The lock of `server.json` and whether anyone may read the project without a token (P11),
    /// shared with every other instance of the same store.
    pub(crate) settings: Arc<SettingsCell>,
    /// The trunks of the project this one belongs to (P1), and whether this one still takes changes.
    pub(crate) family: Arc<crate::trunks::Family>,
    pub(crate) closed: AtomicBool,
    /// Set by `project_delete`: no folder is handed out and the background threads end.
    pub(crate) retired: AtomicBool,
    /// Held by the verifier while it looks at the tip, so that `project_delete` never pulls the
    /// store from under a round.
    pub(crate) tick: Mutex<()>,
    /// The grafts read from this trunk's log so far (records never change).
    pub(crate) grafts: Mutex<crate::graft::GraftIndex>,
    /// Held while a push writes and while `push_unlink` marks the link.
    pub(crate) push_turn: Mutex<()>,
    /// Who works on this trunk now (P16 R3).
    pub(crate) presence: Mutex<crate::presence::Registry>,
    /// Held while the notices of this trunk are read and written (P16 R4).
    pub(crate) inbox: Mutex<()>,
    /// The drafts already worked out, by `(base, photo)`. Every `status`, `sync`, `start` and
    /// `folders` asks for the draft of every busy folder, and both trees of a large project cost
    /// more to read than all the rest of the request.
    pub(crate) drafts: Mutex<Drafts>,
    /// The queued `land`s of a copy (`land_queue`).
    pub(crate) queues: crate::land_queue::Queues,
    /// Told when the trunk moves, for the main folder.
    pub(crate) follow_hook: crate::main_folder::FollowHook,
    runtimes: Mutex<HashMap<String, Arc<Mutex<FolderRuntime>>>>,
}

/// Default of [`Project::replan_limit`].
pub const DEFAULT_REPLAN_LIMIT: usize = 50;

/// What one photo produced.
#[derive(Debug, Clone)]
pub struct Photo {
    /// The folder's manifest.
    pub manifest: Manifest,
    /// Hash of the stored manifest blob.
    pub hash: Hash,
    /// The id recorded in the card.
    pub id: PhotoId,
    /// Contents that were new to the store.
    pub new_blobs: usize,
}

/// A [`Photo`] whose manifest is shared with the folder's scan cache, not a copy of it: for a
/// reader that only looks at it.
#[derive(Debug, Clone)]
pub(crate) struct SharedPhoto {
    pub(crate) manifest: Arc<Manifest>,
    pub(crate) hash: Hash,
    pub(crate) id: PhotoId,
    pub(crate) new_blobs: usize,
}

impl SharedPhoto {
    fn owned(self) -> Photo {
        Photo {
            manifest: Arc::unwrap_or_clone(self.manifest),
            hash: self.hash,
            id: self.id,
            new_blobs: self.new_blobs,
        }
    }
}

impl Project {
    /// Whether the project's `[land]` may widen the server's filter.
    pub(crate) fn widens_filter(&self) -> bool {
        self.ext.policy.widens_filter
    }

    /// The permission every project command asks for: `Unsupported` (`host_only` or
    /// `server_exec_off`) when there is none.
    pub(crate) fn exec_permit(&self) -> Result<ExecPermit> {
        let Some(reason) = self.exec_off() else {
            return Ok(ExecPermit::grant());
        };
        let message = if reason == "windows" {
            msg!(es: "jig en Windows todavía no ejecuta los comandos de un proyecto (setup, pruebas, verificación, resolutor); los corre un runner u otra máquina", en: "jig on Windows does not run a project's commands yet (setup, tests, verification, resolver); a runner or another machine runs them").get().to_string()
        } else if reason == "host_only" {
            msg!(es: "este jigd solo aloja (host_only): no ejecuta comandos de ningún proyecto; los corre un runner o tu máquina", en: "this jigd only hosts (host_only): it runs no project’s commands; a runner or your machine runs them").get().to_string()
        } else {
            tr!(es: "este jigd no ejecuta comandos del proyecto {name}: quien administra el servidor lo permite con `jig project server-exec {name} on`; mientras, los corre un runner o tu máquina", en: "this jigd does not run commands of project {name}: whoever runs the server allows it with `jig project server-exec {name} on`; meanwhile a runner or your machine runs them",
                name = self.base_name()
            )
        };
        Err(JigError::new(ErrorCode::Unsupported, message)
            .with_details(serde_json::json!({"reason": reason})))
    }
}

impl Project {
    /// Opens project `name` (running trunk recovery).
    pub fn open(home: &Path, work_default: &Path, name: &str) -> Result<Project> {
        let store = Store::open(home, name)?;
        Ok(Project::build(
            name.to_string(),
            home,
            work_default,
            store,
            Arc::new(crate::trunks::Family::new(name)),
            false,
        ))
    }

    /// Wraps a store that was just created.
    pub fn from_store(home: &Path, work_default: &Path, store: Store) -> Project {
        let name = store.info().name.clone();
        let family = Arc::new(crate::trunks::Family::new(&name));
        Project::build(name, home, work_default, store, family, false)
    }

    pub(crate) fn build(
        name: String,
        home: &Path,
        work_default: &Path,
        store: Store,
        family: Arc<crate::trunks::Family>,
        closed: bool,
    ) -> Project {
        let mut store = store;
        let (of, base, trunk) = (
            home.to_path_buf(),
            family.name.clone(),
            store.trunk().to_string(),
        );
        let follow_hook = crate::main_folder::FollowHook::default();
        let hook = Arc::clone(&follow_hook);
        store.guard_appends(move |record| {
            let writer = crate::writer::Writer::current();
            writer.admit(&of, &base, &trunk)?;
            writer.admit_paths(record.changes.iter().map(|c| &c.path))?;
            // The thread that looks waits for the trunk to settle, so the append is in by then.
            crate::main_folder::moved(&hook);
            Ok(())
        });
        let settings = settings_cell(store.root_dir());
        {
            let _write = lock(&settings.write);
            let public = read_settings(store.root_dir()).is_ok_and(|s| s.public);
            settings.public.store(public, Ordering::Release);
        }
        let project = Project {
            name,
            home: home.to_path_buf(),
            work_default: work_default.to_path_buf(),
            store,
            commit: Mutex::new(()),
            alloc: Mutex::new(()),
            replan_limit: AtomicUsize::new(DEFAULT_REPLAN_LIMIT),
            batcher: Batcher::default(),
            resolver: Default::default(),
            ext: Default::default(),
            dossier: Default::default(),
            search: Default::default(),
            trees: Default::default(),
            tip_size: Mutex::new(None),
            land_max: AtomicU64::new(crate::usage::Intake::default().land_max()),
            tree_caps: crate::usage::Intake::default().tree_caps(),
            settings,
            family,
            closed: AtomicBool::new(closed),
            retired: AtomicBool::new(false),
            tick: Mutex::new(()),
            grafts: Mutex::default(),
            push_turn: Mutex::default(),
            presence: Mutex::default(),
            inbox: Mutex::default(),
            drafts: Mutex::default(),
            queues: Default::default(),
            follow_hook,
            tip_cfg: Mutex::new(None),
            recent: Mutex::new(None),
            runtimes: Mutex::new(HashMap::new()),
        };
        project.apply_quota();
        project
    }

    /// Whether the project is being, or has been, deleted.
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// The last change of this trunk.
    pub fn tip(&self) -> TxId {
        self.store.tip()
    }

    /// The records of the changes in `range`.
    pub fn records(
        &self,
        range: impl std::ops::RangeBounds<u64>,
    ) -> Result<Vec<jig_types::TxRecord>> {
        self.store.records(range)
    }

    /// Whether anyone may read this project without a token. Private unless an administrator said otherwise.
    pub fn is_public(&self) -> bool {
        self.settings.public.load(Ordering::Acquire)
    }

    /// Makes the project readable without a token, or private again; durable before it returns.
    pub fn set_public(&self, public: bool) -> Result<()> {
        update_settings(self.store.root_dir(), |settings| settings.public = public)
    }

    /// Whether the project is public: anyone may read it, or the server said so.
    pub(crate) fn is_public_project(&self) -> Result<bool> {
        Ok(self.is_public() || read_settings(self.store.root_dir())?.public_project)
    }

    /// Says whether the project is public without opening anonymous reading; durable.
    pub(crate) fn set_public_project(&self, public: bool) -> Result<()> {
        update_settings(self.store.root_dir(), |settings| {
            settings.public_project = public
        })
    }

    /// Sets `server_exec` in its own file, under the store's settings lock; durable before it
    /// returns. It is read from disk each time, so every trunk of the project sees it at once. It also
    /// settles a review left by the migration.
    pub(crate) fn set_server_exec(&self, allow: bool) -> Result<()> {
        let _write = lock(&self.settings.write);
        jig_store::write_server_exec(self.store.root_dir(), allow, false)
    }

    /// Whether the project was created by a request in English.
    pub(crate) fn born_english(&self) -> bool {
        read_settings(self.store.root_dir()).is_ok_and(|s| s.kit_language.as_deref() == Some("en"))
    }

    /// The limit of what the project may take on disk, when somebody set one.
    pub fn quota_bytes(&self) -> Result<Option<u64>> {
        Ok(read_settings(self.store.root_dir())?.quota_bytes)
    }

    /// Sets or removes that limit; durable before it returns.
    pub(crate) fn set_quota(&self, quota_bytes: Option<u64>) -> Result<()> {
        update_settings(self.store.root_dir(), |settings| {
            settings.quota_bytes = quota_bytes;
        })?;
        self.apply_quota();
        Ok(())
    }

    /// Directory of the folder cards.
    pub fn cards_dir(&self) -> PathBuf {
        self.store.folders_dir()
    }

    /// Directory of the persisted stat caches.
    pub(crate) fn cache_dir(&self) -> PathBuf {
        self.store.dir().join("cache")
    }

    /// Directory of the stored test receipts.
    pub fn receipts_dir(&self) -> PathBuf {
        self.store.dir().join("receipts")
    }

    /// Path of the server socket.
    pub fn socket_path(&self) -> PathBuf {
        jig_fs::socket_path(&self.home)
    }

    /// Moves aside every folder card that no longer parses (a power cut can leave one full of
    /// zeros) or cannot be read (see [`jig_fs::unreadable`]), and the files of its folder, which nothing can place without the card. Nothing is
    /// deleted; the folder's slot is free again. Returns `(folder, time)` of what was set aside.
    pub(crate) fn set_aside_bad_cards(&self) -> Result<Vec<(String, u64)>> {
        let mut lost = Vec::new();
        let cards = self.cards_dir();
        let entries = match std::fs::read_dir(&cards) {
            // On a server it is always empty, and many backup tools do not keep empty directories.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&cards)?;
                return Ok(lost);
            }
            entries => entries?,
        };
        for entry in entries {
            let name = entry?.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            // Any other error stays where it is: the project says it and is not served.
            if !valid_folder_id(id)
                || !(std::fs::read(cards.join(format!("{id}.json")))
                    .is_err_and(|e| jig_fs::unreadable(&e))
                    || matches!(FolderCard::load(&cards, id), Err(e) if e.code == ErrorCode::Corrupt))
            {
                continue;
            }
            let at = now_ms();
            // The server's own folders are made again from nothing.
            // The main folder (slot 0) is not where jig puts folders: nothing of it is renamed.
            if id != BATCH_ID && id != crate::verify::VERIFY_ID && !id.ends_with("-00") {
                let folder = self.work_default.join(&self.name).join(id);
                if std::fs::symlink_metadata(&folder).is_ok() {
                    reap_leftovers(&folder);
                    std::fs::rename(&folder, folder.with_file_name(format!("{id}.corrupt-{at}")))?;
                }
            }
            let _ = std::fs::remove_file(self.cache_dir().join(format!("{id}.json")));
            let rename = cards.join(format!("{id}.rename"));
            if rename.exists() {
                std::fs::rename(&rename, cards.join(format!("{id}.rename.corrupt-{at}")))?;
            }
            // Last: cut short before this, the next start does it all again.
            std::fs::rename(
                cards.join(format!("{id}.json")),
                cards.join(format!("{id}.json.corrupt-{at}")),
            )?;
            jig_fs::sync_dir(&cards)?;
            lost.push((id.to_string(), at));
        }
        Ok(lost)
    }

    /// The cards set aside that are still there, as `(folder, time)`.
    pub(crate) fn set_aside_cards(&self) -> Vec<(String, u64)> {
        let Ok(dir) = std::fs::read_dir(self.cards_dir()) else {
            return Vec::new();
        };
        let mut lost: Vec<(String, u64)> = dir
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let (id, at) = name.split_once(".json.corrupt-")?;
                Some((id.to_string(), at.parse().ok()?))
            })
            .collect();
        lost.sort();
        lost
    }

    /// What `health` and the log say of a card set aside.
    pub(crate) fn lost_card_warning(&self, id: &str, at: u64) -> String {
        let card = self.cards_dir().join(format!("{id}.json.corrupt-{at}"));
        let files = self
            .work_default
            .join(&self.name)
            .join(format!("{id}.corrupt-{at}"));
        let draft = if files.is_dir() {
            tr!(es: "sus archivos quedaron en {} y su borrador sin entrar ya no está en jig", en: "its files are in {} and its unlanded draft is no longer in jig",
                files.display()
            )
        } else {
            msg!(es: "su borrador sin entrar puede haberse perdido", en: "its unlanded draft may have been lost").get().to_string()
        };
        tr!(es: "la ficha de la carpeta {id} estaba dañada y se apartó en {}: {draft}; lo entrado en el tronco no se tocó (borra la ficha apartada para quitar este aviso)", en: "the card of folder {id} was damaged and was set aside at {}: {draft}; what landed on the trunk was not touched (delete the set-aside card to clear this warning)",
            card.display()
        )
    }

    /// Every card, ordered by slot.
    pub fn list_cards(&self) -> Result<Vec<FolderCard>> {
        let mut cards = Vec::new();
        for entry in std::fs::read_dir(self.cards_dir())? {
            let name = entry?.file_name();
            let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            if valid_folder_id(id) && id != BATCH_ID && id != crate::verify::VERIFY_ID {
                cards.push(FolderCard::load(&self.cards_dir(), id)?);
            }
        }
        cards.sort_by_key(|c| c.slot);
        Ok(cards)
    }

    /// The registered template directory, if any.
    pub fn template(&self) -> Result<Option<PathBuf>> {
        Ok(read_settings(self.store.root_dir())?
            .template
            .map(PathBuf::from))
    }

    /// The tip's configuration.
    pub fn tip_config(&self) -> Result<ProjectConfig> {
        Ok(self.tip_with_config()?.1)
    }

    /// The tip and its configuration. It is remembered apart from the tree it was read from: whoever
    /// asks for it every few seconds does not keep a whole tree in memory.
    pub(crate) fn tip_with_config(&self) -> Result<(TxId, ProjectConfig)> {
        let tip = self.store.tip();
        if tip.0 == 0 {
            return Ok((tip, ProjectConfig::default()));
        }
        let hash = self.store.record_head(tip)?.manifest;
        if let Some((of, cfg)) = &*lock(&self.tip_cfg)
            && *of == hash
        {
            return Ok((tip, cfg.clone()));
        }
        let cfg = ProjectConfig::from_manifest(&self.store, &*self.store.manifest_shared(&hash)?)?;
        *lock(&self.tip_cfg) = Some((hash, cfg.clone()));
        Ok((tip, cfg))
    }

    /// What is in force of `[scan]` at the tip, as `project_info` says it; `{"error"}` when the
    /// tip's `jig.toml` cannot be read.
    pub(crate) fn effective_scan(&self) -> serde_json::Value {
        match self.tip_config() {
            Ok(cfg) => serde_json::json!(jig_core::review::effective_scan(cfg.scan.as_ref())),
            Err(e) => serde_json::json!({"error": e.message}),
        }
    }

    /// Whether `.env` and key files are stopped by name before anything looks at the change: only
    /// while the `jig.toml` of the tip cannot be read. Else `[scan]` judges the change.
    pub(crate) fn stops_secret_names(&self) -> bool {
        self.tip_config().is_err()
    }

    /// Tells `cache` whether to stop `.env` and key files by name and, where it does, to take the
    /// ones the tip or one of `trees` already holds: the brakes are for what enters the trunk, never
    /// for a folder made or brought up to date from it.
    pub(crate) fn set_secret_brakes(
        &self,
        cache: &mut StatCache,
        trees: &[&Manifest],
    ) -> Result<()> {
        let stops = self.stops_secret_names();
        cache.set_lets_secrets(!stops);
        if stops {
            let (_, tip) = self.store.tip_manifest_shared()?;
            let mut held = vec![&*tip];
            held.extend_from_slice(trees);
            cache.set_held_secrets(&held);
        }
        Ok(())
    }

    /// The tip, its manifest and the configuration it holds.
    pub fn tip_state(&self) -> Result<TipState> {
        let (tip, manifest) = self.store.tip_manifest_shared()?;
        let cfg = ProjectConfig::from_manifest(&self.store, &manifest)?;
        Ok((tip, manifest, cfg))
    }

    /// Undoes what a crash left half-done in `start`, before the server accepts requests: a folder
    /// whose creation never finished is removed, a free folder that was being reset to a new task
    /// is free again (an interrupted write into it is finished when it is next opened). A folder the
    /// server took for a request before it started is released, its draft in a photo. Returns
    /// `(abandoned creations, reservations released)`.
    pub fn recover_reservations(&self) -> Result<(usize, usize)> {
        let (mut removed, mut released) = (0, 0);
        for mut card in self.list_cards()? {
            if self.other_home(Path::new(&card.path)).is_some() {
                continue;
            }
            match card.state {
                FolderState::Creating => {
                    // The main folder is the person's: only its card goes.
                    if !card.main {
                        let _ = std::fs::remove_dir_all(&card.path);
                    }
                    std::fs::remove_file(self.cards_dir().join(format!("{}.json", card.id)))?;
                    removed += 1;
                }
                FolderState::Assigning => {
                    card.free();
                    card.save(&self.cards_dir())?;
                    released += 1;
                }
                // Only what was taken before this server started: a later one is being served.
                FolderState::Busy
                    if card
                        .for_request_ms
                        .is_some_and(|at| at <= self.ext.server_since_ms) =>
                {
                    match self.release_scratch(&card.id, card.agent.as_deref()) {
                        Ok(_) => released += 1,
                        // It stays busy: not a reason for the server not to start.
                        // The log of jigd is not translated.
                        // lang:end
                        Err(e) => eprintln!("jig: no se pudo soltar {}: {}", card.id, e.message),
                        // lang:begin
                    }
                }
                FolderState::Busy => {
                    let finished = self.with_folder(&card.id, |ctx| ctx.finish_interrupted_land());
                    // The folder keeps its files; its next command says what is wrong with it.
                    if let Err(e) = finished {
                        eprintln!(
                            // The log of jigd is not translated.
                            // lang:end
                            "jig: no se pudo poner al día {} tras el reinicio: {}",
                            // lang:begin
                            card.id,
                            e.message
                        );
                    }
                }
                FolderState::Free => {}
            }
        }
        Ok((removed, released))
    }

    /// Kills the process groups of commands a previous server left running in this project's
    /// folders; returns how many.
    pub fn reap_leftover_commands(&self) -> Result<usize> {
        let in_folders: usize = self
            .list_cards()?
            .iter()
            .filter(|card| self.other_home(Path::new(&card.path)).is_none())
            .map(|card| reap_leftovers(Path::new(&card.path)))
            .sum();
        Ok(in_folders
            + reap_leftovers(&self.batch_dir())
            + reap_leftovers(&self.verify_dir())
            + self.reap_resolver_packages())
    }

    /// The home the marker of the folder at `path` names, when it is another one that is still
    /// there: a `jigd` with a copy of this home's cards must not take its folders over. A home that
    /// was moved leaves nothing behind, and its folders follow it.
    fn other_home(&self, path: &Path) -> Option<std::path::PathBuf> {
        let marker = std::fs::read(path.join(".jig").join("folder.json")).ok()?;
        let marker: serde_json::Value = serde_json::from_slice(&marker).ok()?;
        let theirs = jig_fs::canonicalize(marker["home"].as_str()?).ok()?;
        (jig_fs::canonicalize(&self.home).ok()? != theirs).then_some(theirs)
    }

    /// Writes what the stat caches hold and their files do not: for a server that stops.
    pub(crate) fn save_folder_caches(&self) {
        let slots: Vec<_> = lock(&self.runtimes)
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        for (id, slot) in slots {
            let Ok(mut rt) = slot.try_lock() else {
                continue;
            };
            let path = self.cache_dir().join(format!("{id}.json"));
            if let Some(cache) = rt.cache.as_mut() {
                let _ = cache.save_if_changed(&path);
            }
        }
    }

    /// Lets go of what is remembered of the folders nobody is using, writing what is worth it; the
    /// next command of each reads it from disk.
    pub(crate) fn release_folder_caches(&self) {
        let slots: Vec<_> = lock(&self.runtimes)
            .iter()
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        for (id, slot) in slots {
            let Ok(mut rt) = slot.try_lock() else {
                continue;
            };
            let path = self.cache_dir().join(format!("{id}.json"));
            // One that cannot be written stays: it says what the disk does not.
            if rt
                .cache
                .as_mut()
                .is_some_and(|c| !worth_writing(c, &path) || c.save_if_changed(&path).is_ok())
            {
                rt.cache = None;
            }
        }
    }

    /// Lets go of what is remembered of one folder, if nobody is using it.
    pub(crate) fn release_folder_cache(&self, id: &str) {
        let slot = self.runtime_slot(id);
        let Ok(mut rt) = slot.try_lock() else {
            return;
        };
        let path = self.cache_dir().join(format!("{id}.json"));
        if rt
            .cache
            .as_mut()
            .is_some_and(|c| !worth_writing(c, &path) || c.save_if_changed(&path).is_ok())
        {
            rt.cache = None;
        }
    }

    /// How many folders are remembered (tests).
    pub(crate) fn folder_caches_held(&self) -> usize {
        let slots: Vec<_> = lock(&self.runtimes).values().cloned().collect();
        slots.iter().filter(|s| lock(s).cache.is_some()).count()
    }

    fn runtime_slot(&self, id: &str) -> Arc<Mutex<FolderRuntime>> {
        let mut map = lock(&self.runtimes);
        map.entry(id.to_string()).or_default().clone()
    }

    /// Like [`Project::with_folder`], but `None` when another operation holds the folder.
    pub fn try_with_folder<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Option<Result<T>> {
        let slot = self.runtime_slot(id);
        let guard = match slot.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        Some(self.with_guard(id, guard, f))
    }

    /// Runs `f` with the folder lock held and the card loaded; the card is not saved automatically.
    pub fn with_folder<T>(
        &self,
        id: &str,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        let slot = self.runtime_slot(id);
        let guard = lock(&slot);
        self.with_guard(id, guard, f)
    }

    /// The folder of `card` with its lock held, as the card says: no write is finished and nothing
    /// is read from disk. For a main folder that moved, or whose project is going.
    pub(crate) fn with_card<T>(
        &self,
        card: FolderCard,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        let slot = self.runtime_slot(&card.id);
        let rt = lock(&slot);
        let mut ctx = FolderCtx {
            p: self,
            card,
            preapproved: None,
            scratch: false,
            stuck: None,
            leave_files: false,
            rt,
        };
        f(&mut ctx)
    }

    /// Like [`Project::with_folder`], to let a folder go: a write that cannot be finished is dropped
    /// (and left in [`FolderCtx::stuck`]) instead of standing in the way. With `scratch` the folder
    /// is one the server took for a request's own files.
    pub(crate) fn with_folder_letting_go<T>(
        &self,
        id: &str,
        scratch: bool,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        let slot = self.runtime_slot(id);
        let guard = lock(&slot);
        self.with_guard_as(id, guard, Some(scratch), f)
    }

    fn with_guard<'a, T>(
        &'a self,
        id: &str,
        guard: MutexGuard<'a, FolderRuntime>,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_guard_as(id, guard, None, f)
    }

    fn with_guard_as<'a, T>(
        &'a self,
        id: &str,
        guard: MutexGuard<'a, FolderRuntime>,
        let_go: Option<bool>,
        f: impl FnOnce(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        // Every operation on a folder passes the gate `gc` closes (reentrant for nested operations).
        // The verifier's folder is the exception: its runs last as long as a battery, so the verifier
        // enters the gate itself only for the steps that make references (review RB11).
        let _gate = (id != crate::verify::VERIFY_ID).then(|| self.ext.gate.enter());
        let card = FolderCard::load(&self.cards_dir(), id)?;
        if let Some(home) = self.other_home(Path::new(&card.path)) {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{} es de otro hogar de jig ({}): no se toca", en: "{} belongs to another jig home ({}): it is left alone",
                    card.path,
                    home.display()
                ),
            )
            .server_path(Path::new(&card.path)));
        }
        let mut ctx = FolderCtx {
            p: self,
            card,
            preapproved: None,
            scratch: let_go == Some(true),
            stuck: None,
            leave_files: false,
            rt: guard,
        };
        if let Some(pending) = ctx.card.pending.clone()
            && let Err(e) = ctx.finish_pending(&pending)
        {
            if let_go.is_none() {
                return Err(e);
            }
            ctx.card.pending = None;
            ctx.stuck = Some((pending.base_tx, e));
        }
        f(&mut ctx)
    }
}

/// A working folder with its lock held: every operation on a folder goes through this.
pub struct FolderCtx<'a> {
    /// The project.
    pub p: &'a Project,
    /// The folder's card (call [`FolderCtx::save`] to persist changes).
    pub card: FolderCard,
    /// Set while the change this folder holds was already approved by a person (who): it is not
    /// held for approval again and its record names the approver.
    pub(crate) preapproved: Option<String>,
    /// Set while the server writes a request's own files into the folder it took for them: what is
    /// ignored there was left by someone else.
    pub(crate) scratch: bool,
    /// The write (the trunk transaction it was bringing, and why it failed) that was dropped to let
    /// the folder go.
    pub(crate) stuck: Option<(u64, JigError)>,
    /// Set while the folder's queue is sent by something that is not an order of it (the tick,
    /// another folder's order): no file of the folder is changed, only its card and what `.jig`
    /// keeps of the queue.
    pub(crate) leave_files: bool,
    rt: MutexGuard<'a, FolderRuntime>,
}

impl FolderCtx<'_> {
    /// Refuses a request from an agent that named itself when the folder now belongs to another one.
    ///
    /// The folder id alone identifies nobody: a request retried after a crash, or a late one, can
    /// arrive when the folder has already been released and given to someone else. A caller that
    /// gave no agent id (or a folder assigned without one) is not checked.
    pub fn check_owner(&self, caller: Option<&str>) -> Result<()> {
        match caller {
            Some(agent)
                if self.card.agent_explicit
                    && self.card.agent.as_deref() != Some(agent)
                    && !self
                        .card
                        .agent
                        .as_deref()
                        .is_some_and(|owner| crate::agent_settings::is_ancestor(agent, owner)) =>
            {
                let owner = self.card.agent.as_deref().unwrap_or("");
                Err(JigError::invalid(tr!(es: "la carpeta {} ya no es tuya: es de {owner} (tarea: {}) y tú eres {agent}. Usa jig start para tener la tuya", en: "folder {} is no longer yours: it belongs to {owner} (task: {}) and you are {agent}. Use jig start to get your own",
                    self.card.id,
                    self.card.task.as_deref().unwrap_or("-")
                ))
                .with_details(serde_json::json!({
                    "reason": "not_owner",
                    "owner": owner,
                    "task": self.card.task,
                    "you": agent,
                    "next": msg!(es: "jig start \"tarea\"  (o trabaja en la carpeta que corresponde a tu identidad)", en: "jig start \"task\"  (or work in the folder that matches your identity)").get(),
                })).with_next(msg!(es: "jig start \"tarea\"", en: "jig start \"task\"").get()))
            }
            None if self.card.agent_explicit
                && self
                    .p
                    .tip_config()
                    .is_ok_and(|cfg| cfg.agent_kit.requires_identity()) =>
            {
                Err(JigError::invalid(tr!(es: "la carpeta {} es de {}: este proyecto exige decir quién eres (JIG_AGENT o --agent)", en: "folder {} belongs to {}: this project requires you to say who you are (JIG_AGENT or --agent)",
                    self.card.id,
                    self.card.agent.as_deref().unwrap_or("-")
                ))
                .with_details(serde_json::json!({"reason": "identity_required", "owner": self.card.agent})))
            }
            _ => Ok(()),
        }
    }

    /// The folder's path.
    pub fn path(&self) -> PathBuf {
        PathBuf::from(&self.card.path)
    }

    /// Persists the card, after making durable the contents it refers to.
    pub fn save(&self) -> Result<()> {
        self.p.store.sync_blobs()?;
        self.card.save(&self.p.cards_dir())
    }

    /// Drops what the last scans remember, on disk too: they name contents by hash.
    pub(crate) fn forget_scan(&mut self) {
        self.rt.cache = None;
        let _ = std::fs::remove_file(self.p.cache_dir().join(format!("{}.json", self.card.id)));
    }

    /// Scans the folder and stores its manifest, without recording a photo.
    pub fn scan(&mut self) -> Result<Photo> {
        Ok(self.scan_shared()?.owned())
    }

    /// [`FolderCtx::scan`] without copying the manifest.
    pub(crate) fn scan_shared(&mut self) -> Result<SharedPhoto> {
        self.scan_looking(None)
    }

    /// The scan of the whole folder or, with `only`, of those paths (see [`StatCache::scan_only`]).
    fn scan_looking(&mut self, mut only: Option<&[RelPath]>) -> Result<SharedPhoto> {
        #[cfg(test)]
        SCANS.with(|n| n.set(n.get() + 1));
        let cache_path = self.p.cache_dir().join(format!("{}.json", self.card.id));
        let folder = self.path();
        self.ensure_main_there()?;
        self.release_changed_kit_files()?;
        // A rename that was cut is ended first: half done, its files would read as deleted.
        let record = self.rename_record();
        if record.exists() && self.folds() {
            // Directories may be renamed under paths nobody listed.
            only = None;
            let base = self.base().unwrap_or_default();
            jig_scan::finish_renames(&folder, &record, &base, self.holds_nobodys_work())?;
        }
        // The folder's base is the trunk it was made from, which the tip may have left behind.
        let held_base = match self.p.stops_secret_names() {
            true => self.p.store.manifest_shared(&self.card.base).ok(),
            false => None,
        };
        let rt = &mut *self.rt;
        let cache = rt
            .cache
            .get_or_insert_with(|| StatCache::load(&cache_path).unwrap_or_default());
        cache.set_intake_limit(Some(self.p.land_max.load(Ordering::Relaxed)));
        let held: Vec<&Manifest> = held_base.iter().map(|base| &**base).collect();
        self.p.set_secret_brakes(cache, &held)?;
        let mut out = match only {
            Some(paths) => cache.scan_only(&folder, &self.p.store, paths)?,
            None => cache.scan_shared(&folder, &self.p.store)?,
        };
        let base = self.p.store.manifest_shared(&self.card.base)?;
        // The cache does not remember these: the hash it noted, if any, is not this photo's.
        let versioned =
            cache.add_versioned_shared(&folder, &self.p.store, &base, &mut out.manifest)?;
        if versioned {
            out.manifest_hash = None;
        }
        // A Windows disk keeps no executable bit, and a Windows drive seen from WSL shows it on
        // every file: the bit is the base's, not the disk's.
        let bits_from_base = cfg!(windows) || jig_fs::windows_mount(&folder).is_some();
        if bits_from_base {
            let base = self.p.store.manifest_shared(&self.card.base)?;
            let disk = Arc::unwrap_or_clone(out.manifest);
            out.manifest = Arc::new(crate::winmount::keep_base_modes(&base, disk)?);
            out.manifest_hash = None;
        }
        let mut trimmed = false;
        if self.card.main
            && let Some(kept) = crate::main_folder::without_own_empty_dirs(&base, &out.manifest)
        {
            out.manifest = Arc::new(kept);
            out.manifest_hash = None;
            trimmed = true;
        }
        // Nothing changed since a scan whose manifest is already stored: no need to store it again.
        let hash = match out.manifest_hash {
            Some(hash) => hash,
            None => {
                let hash = self.p.store.put_manifest_valid(&out.manifest)?;
                // The cache remembers what the disk says, not what was made of it.
                if !bits_from_base && !versioned && !trimmed {
                    cache.note_manifest_hash(hash);
                }
                hash
            }
        };
        // The cache names contents by hash: they must be durable before it can be.
        self.p.store.sync_blobs()?;
        if worth_writing(cache, &cache_path) {
            cache.save_if_changed(&cache_path)?;
        }
        Ok(SharedPhoto {
            manifest: out.manifest,
            hash,
            id: PhotoId(0),
            new_blobs: out.new_blobs.len(),
        })
    }

    /// What the folder holds, read without writing anything: for a disk with no room. The
    /// manifest names contents the store may not have.
    pub(crate) fn look(&mut self) -> Result<Manifest> {
        let mut cache = StatCache::new();
        cache.set_hash_only();
        let base = self.p.store.manifest_shared(&self.card.base)?;
        self.p.set_secret_brakes(&mut cache, &[&base])?;
        let folder = self.path();
        let mut out = cache.scan_shared(&folder, &self.p.store)?;
        cache.add_versioned_shared(&folder, &self.p.store, &base, &mut out.manifest)?;
        // Nothing reads this cache again: without its copy the manifest is handed over whole.
        cache.drop_warm();
        let mut manifest = Arc::unwrap_or_clone(out.manifest);
        if cfg!(windows) || jig_fs::windows_mount(&folder).is_some() {
            manifest = crate::winmount::keep_base_modes(&base, manifest)?;
        }
        if self.card.main
            && let Some(kept) = crate::main_folder::without_own_empty_dirs(&base, &manifest)
        {
            manifest = kept;
        }
        Ok(manifest)
    }

    /// Scans the folder and records the result as a photo (an unchanged folder reuses the last one).
    pub fn photo(&mut self, reason: &str) -> Result<Photo> {
        Ok(self.photo_shared(reason)?.owned())
    }

    /// [`FolderCtx::photo`] without copying the manifest.
    pub(crate) fn photo_shared(&mut self, reason: &str) -> Result<SharedPhoto> {
        self.photo_looking(reason, None)
    }

    /// A photo that looks only at `paths` and takes the rest as the last scan saw it (see
    /// [`StatCache::scan_only`]): only for the automatic ones.
    pub(crate) fn photo_of(&mut self, reason: &str, paths: &[RelPath]) -> Result<Photo> {
        Ok(self.photo_looking(reason, Some(paths))?.owned())
    }

    fn photo_looking(&mut self, reason: &str, only: Option<&[RelPath]>) -> Result<SharedPhoto> {
        let mut photo = self.scan_looking(only)?;
        photo.id = self.record_photo(photo.hash, reason, photo.manifest.len())?;
        Ok(photo)
    }

    fn record_photo(&mut self, manifest: Hash, reason: &str, files: usize) -> Result<PhotoId> {
        let id = self.card.add_photo(manifest, reason);
        self.save()?;
        self.p.events().emit_photo(
            &self.card.id,
            serde_json::json!({
                "folder": self.card.id,
                "agent": self.card.agent,
                "photo": id.0,
                "reason": reason,
                "files": files,
            }),
        );
        Ok(id)
    }

    /// The folder's per-path base manifest.
    pub fn base(&self) -> Result<Manifest> {
        // A copy of the caller's own; the parsed one is kept once for everybody.
        Ok((*self.base_shared()?).clone())
    }

    /// [`FolderCtx::base`] without the copy.
    pub(crate) fn base_shared(&self) -> Result<Arc<Manifest>> {
        self.p.store.manifest_shared(&self.card.base)
    }

    /// Frees what the server keeps in memory about this folder (the folder was released).
    pub fn drop_memory(&mut self) {
        let cache_path = self.p.cache_dir().join(format!("{}.json", self.card.id));
        if let Some(cache) = self.rt.cache.as_mut() {
            let _ = cache.save_if_changed(&cache_path);
            cache.drop_warm();
        }
    }

    /// Takes into the folder's stat cache files known to hold what the store already has.
    pub(crate) fn seed_placed(&mut self, stamps: &[crate::tree_cache::Stamp]) {
        let path = self.p.cache_dir().join(format!("{}.json", self.card.id));
        let cache = self
            .rt
            .cache
            .get_or_insert_with(|| StatCache::load(&path).unwrap_or_default());
        cache.seed_stamps(stamps);
    }

    /// For a folder just filled with exactly the tree stored as `manifest`: what the disk shows of
    /// its files goes into the stat cache and the photo is recorded without reading it all back.
    pub(crate) fn note_placed(
        &mut self,
        stamps: &[crate::tree_cache::Stamp],
        manifest: Hash,
        files: usize,
    ) -> Result<()> {
        self.seed_placed(stamps);
        let path = self.p.cache_dir().join(format!("{}.json", self.card.id));
        let cache = self.rt.cache.get_or_insert_default();
        // The cache names contents by hash: they must be durable before it can be.
        self.p.store.sync_blobs()?;
        if worth_writing(cache, &path) {
            cache.save_if_changed(&path)?;
        }
        self.record_photo(manifest, "rebase", files)?;
        Ok(())
    }

    /// Takes into the folder's stat cache what was just written into it.
    fn seed_scan(&mut self, done: &ApplyOutcome) {
        let path = self.p.cache_dir().join(format!("{}.json", self.card.id));
        let cache = self
            .rt
            .cache
            .get_or_insert_with(|| StatCache::load(&path).unwrap_or_default());
        cache.seed(done);
    }

    /// Makes `manifest` the folder's base, recorded as brought to trunk transaction `tx`.
    pub fn set_base(&mut self, manifest: &Manifest, tx: TxId) -> Result<()> {
        self.card.base = self.p.store.put_manifest(manifest)?;
        self.card.base_tx = tx.0;
        Ok(())
    }

    /// Before another tree is written where commands run (see [`jig_fs::wait_past_second`]). Without
    /// a note of the last use (the server just started) it counts from now.
    pub(crate) fn wait_new_second(&self) {
        jig_fs::wait_past_second(self.rt.used.unwrap_or_else(std::time::SystemTime::now));
    }

    /// Notes that the folder was just written into or run in.
    pub(crate) fn mark_used(&mut self) {
        self.rt.used = Some(std::time::SystemTime::now());
    }

    /// Writes into the folder only what differs between `from` and `to`.
    pub fn apply(&self, from: &Manifest, to: &Manifest) -> Result<ApplyOutcome> {
        // Where the server builds and tests, a file that changes always gets the time of the write:
        // an old time would let a build cache keep what it made of another version.
        let builds =
            self.card.id == crate::batch::BATCH_ID || self.card.id == crate::verify::VERIFY_ID;
        let options = ApplyOptions {
            preserve_mtime: !builds
                && self
                    .p
                    .tip_config()
                    .map(|cfg| cfg.preserve_mtime())
                    .unwrap_or(false),
            versioned: true,
            clear_empty_dirs: self.card.main,
        };
        let path = self.path();
        let mut from = std::borrow::Cow::Borrowed(from);
        if self.folds() {
            // Refused before the first rename, not after it.
            jig_scan::check_writable(&path, to)?;
            // Where the folder is nobody's work all it holds counts as held, and the rest (ignored
            // or untracked output) goes with the old spelling.
            let servers = self.holds_nobodys_work();
            let held;
            let base: &Manifest = if servers {
                &from
            } else {
                held = self.p.store.manifest_shared(&self.card.base)?;
                &held
            };
            let mut names = jig_scan::Respelling::between(base, to);
            if servers {
                names.discard = jig_scan::Discard::All;
            }
            names.record = Some(self.rename_record());
            jig_scan::finish_renames(&path, &self.rename_record(), base, servers)?;
            jig_scan::respell(&path, names, false)?;
            let respelled = jig_core::respell(&from, base, to);
            from = std::borrow::Cow::Owned(respelled);
        }
        apply_with(&path, &from, to, &self.p.store, options)
    }

    /// Where a directory rename of this folder is written down while it is made: beside its card.
    pub(crate) fn rename_record(&self) -> std::path::PathBuf {
        self.p.cards_dir().join(format!("{}.rename", self.card.id))
    }

    /// Whether the folder's disk folds names, tried each time: a folder can move to another disk.
    pub(crate) fn folds(&self) -> bool {
        jig_fs::folds_names(&self.path()).unwrap_or(false)
    }

    /// The check and verification folders are the server's, and a folder with no task (free or being
    /// given to one) has had its draft photographed, and a folder taken for a request's own files is
    /// `scratch`: what is in them is nobody's work.
    fn holds_nobodys_work(&self) -> bool {
        // What the main folder holds is the person's in any state.
        !self.card.main
            && (self.scratch
                || self.card.id == crate::batch::BATCH_ID
                || self.card.id == crate::verify::VERIFY_ID
                || self.card.state != FolderState::Busy)
    }

    /// Fails, before anything is written or recorded as to be written, when a directory the trunk
    /// respelled holds what is not the trunk's.
    pub(crate) fn check_respelling(&self, base: &Manifest, to: &Manifest) -> Result<()> {
        if !self.holds_nobodys_work() && self.folds() {
            let wanted = jig_scan::Respelling::between(base, to);
            jig_scan::respell(&self.path(), wanted, true)?;
        }
        Ok(())
    }

    /// Writes `to` over `from` into the folder and makes `new_base` (at `base_tx`) the folder's base.
    ///
    /// The intent is saved before the first file is touched, so a crash cannot leave files from the
    /// trunk in the folder under the old base (they would read as the agent's own draft). A card found
    /// with an intent finishes it before anything else (`apply` skips what is already in place).
    /// The base never claims content the disk does not have: a path `apply` skipped because the
    /// agent changed it keeps its old base entry, and a path the folder's rules ignore leaves the
    /// base (the photo cannot see it, so a base entry would read as a deletion in the draft).
    pub fn rebase_apply(
        &mut self,
        from: &Manifest,
        to: &Manifest,
        new_base: &Manifest,
        base_tx: TxId,
    ) -> Result<ApplyOutcome> {
        self.rebase_apply_noting(from, to, new_base, base_tx, None, None)
    }

    /// Like [`FolderCtx::rebase_apply`], for a write that leaves conflict marks or a graft: the card
    /// learns of them when the write is complete, in this process or in the next.
    pub(crate) fn rebase_apply_noting(
        &mut self,
        from: &Manifest,
        to: &Manifest,
        new_base: &Manifest,
        base_tx: TxId,
        marked: Option<Vec<MarkedFile>>,
        graft: Option<jig_types::Graft>,
    ) -> Result<ApplyOutcome> {
        let known = StoredAs::default();
        self.write_over(from, to, new_base, base_tx, known, (marked, graft))
    }

    /// Like [`FolderCtx::rebase_apply`], for manifests the caller has already stored.
    pub(crate) fn rebase_apply_stored(
        &mut self,
        from: &Manifest,
        to: &Manifest,
        new_base: &Manifest,
        base_tx: TxId,
        known: StoredAs,
    ) -> Result<ApplyOutcome> {
        self.write_over(from, to, new_base, base_tx, known, (None, None))
    }

    /// The hash of `manifest`, storing it unless `known` names it and it is there.
    fn stored(&self, manifest: &Manifest, known: Option<Hash>) -> Result<Hash> {
        match known {
            Some(hash) if self.p.store.contains(&hash) => {
                debug_assert_eq!(hash, manifest.hash());
                Ok(hash)
            }
            _ => self.p.store.put_manifest(manifest),
        }
    }

    fn write_over(
        &mut self,
        from: &Manifest,
        to: &Manifest,
        new_base: &Manifest,
        base_tx: TxId,
        known: StoredAs,
        noted: (Option<Vec<MarkedFile>>, Option<jig_types::Graft>),
    ) -> Result<ApplyOutcome> {
        #[cfg(test)]
        REBASES.with(|n| n.set(n.get() + 1));
        // Refused before the intent is saved: a saved one is retried until it succeeds.
        jig_scan::check_writable(&self.path(), to)?;
        let held = self.p.store.manifest_shared(&self.card.base)?;
        self.check_respelling(&held, to)?;
        // The three stay on disk: a server killed midway finishes the write from them.
        let from_hash = self.stored(from, known.from)?;
        let to_hash = self.stored(to, known.to)?;
        let pending = PendingApply {
            from: from_hash,
            to: to_hash,
            base: match new_base == to {
                true => to_hash,
                false => self.p.store.put_manifest(new_base)?,
            },
            base_tx: base_tx.0,
            marked: noted.0,
            graft: noted.1,
        };
        self.card.pending = Some(pending.clone());
        self.save()?;
        crate::util::crash_point("apply_intent");
        let out = self.finish_write(&pending, from, to, new_base)?;
        // The latest photo must describe the folder as it is now: `folders` computes the draft
        // from it against the new base, and a photo older than this write would count what the
        // trunk just brought in as the agent's own work. An unchanged folder reuses the last photo,
        // and one that had nothing to write is not looked at again.
        let nothing_to_write = pending.from == pending.to
            && self
                .card
                .photos
                .last()
                .is_some_and(|p| p.manifest == pending.from);
        if !nothing_to_write {
            self.photo("rebase")?;
        }
        Ok(out)
    }

    /// Completes a write found half done, from the manifests its intent names.
    pub(crate) fn finish_pending(&mut self, pending: &PendingApply) -> Result<ApplyOutcome> {
        let from = self.p.store.read_manifest(&pending.from)?;
        let to = self.p.store.read_manifest(&pending.to)?;
        let new_base = self.p.store.read_manifest(&pending.base)?;
        self.finish_write(pending, &from, &to, &new_base)
    }

    /// Completes the write described by `pending`, whose manifests are `from`, `to` and
    /// `new_base`, and records its base in the card.
    fn finish_write(
        &mut self,
        pending: &PendingApply,
        from: &Manifest,
        to: &Manifest,
        new_base: &Manifest,
    ) -> Result<ApplyOutcome> {
        // Copied only if the folder keeps something of its own out of it.
        let mut new_base = std::borrow::Cow::Borrowed(new_base);
        let old_base = self.p.store.manifest_shared(&self.card.base)?;
        self.ensure_main_there()?;
        self.make_way_for_trunk(to)?;
        let mut out = self.apply(from, to)?;
        self.seed_scan(&out);
        crate::util::crash_point("apply_written");
        for path in &out.skipped_dirty {
            let new_base = new_base.to_mut();
            match old_base.get(path) {
                Some(entry) => new_base.entries.insert(path.clone(), *entry),
                None => new_base.entries.remove(path),
            };
        }
        // What arrived although the draft's own rules ignore it is versioned all the same: it is said.
        let arrived: Vec<&RelPath> = (out.written.iter())
            .filter(|p| !from.entries.contains_key(*p))
            .collect();
        if !arrived.is_empty() {
            let mut mine = self.tree_rules(from)?;
            out.ignored_tracked = (arrived.into_iter())
                .filter(|p| mine.is_ignored(p))
                .cloned()
                .collect();
        }
        // What was not written because only a local rule hides it leaves the base.
        for path in &out.skipped_ignored {
            new_base.to_mut().entries.remove(path);
        }
        // The main folder is not up to date while a directory of the person keeps a file out.
        let base_tx = match self.blocked_paths(&out.skipped_dirty, to).is_empty() {
            true => pending.base_tx,
            false => self.card.base_tx,
        };
        match new_base {
            std::borrow::Cow::Owned(changed) => self.set_base(&changed, TxId(base_tx))?,
            // As the intent named it, and stored under that name already.
            std::borrow::Cow::Borrowed(_) => {
                self.card.base = pending.base;
                self.card.base_tx = base_tx;
            }
        }
        if let Some(mut marked) = pending.marked.clone() {
            // A file the agent changed meanwhile got no marks: it is not to be read as resolved.
            marked.retain(|m| !out.skipped_dirty.iter().any(|p| p.as_str() == m.path));
            self.card.marked = marked;
        }
        if pending.graft.is_some() {
            self.card.graft = pending.graft.clone();
        }
        self.card.pending = None;
        self.save()?;
        Ok(out)
    }

    /// Of `paths`, the files and links of `tree` that the main folder lacks because a directory of
    /// the person holds something where they go. None in any other folder.
    pub(crate) fn blocked_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a RelPath>,
        tree: &Manifest,
    ) -> Vec<&'a str> {
        if !self.card.main {
            return Vec::new();
        }
        let folder = self.path();
        (paths.into_iter())
            .filter(|p| {
                tree.get(p)
                    .is_some_and(|e| e.kind != jig_types::EntryKind::Dir)
            })
            .filter(|p| jig_scan::is_occupied_dir(&p.to_fs_path(&folder)))
            .map(RelPath::as_str)
            .collect()
    }

    /// The ignore rules the rule files of a tree declare.
    pub(crate) fn tree_rules(&self, tree: &Manifest) -> Result<TreeRules> {
        TreeRules::of_tree(tree, |entry| self.p.store.read(&entry.hash))
    }

    /// The variables the folder's commands run with.
    pub fn env(&self, cfg: &ProjectConfig) -> Vec<(String, String)> {
        let c = &self.card;
        vec![
            ("JIG_PROJECT".into(), c.project.clone()),
            ("JIG_FOLDER".into(), c.id.clone()),
            ("JIG_SLOT".into(), c.slot.to_string()),
            ("JIG_PORT_BASE".into(), cfg.port_base(c.slot).to_string()),
            (
                "JIG_HOME".into(),
                self.p.home.to_string_lossy().into_owned(),
            ),
            ("GOFLAGS".into(), "-trimpath".into()),
        ]
    }

    /// The variables a project command runs with: the folder's, without `JIG_HOME` (the commands
    /// run code of a candidate version, which must not know where the trunk's store and registry
    /// live: review RA7), and with `HOME` inside the folder when the project asks for it.
    pub fn command_env(&self, cfg: &ProjectConfig) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .env(cfg)
            .into_iter()
            .filter(|(name, _)| name != "JIG_HOME")
            .collect();
        if cfg.commands.isolated_home == Some(true) {
            let home = self.path().join(".jig").join("home");
            let _ = std::fs::create_dir_all(&home);
            env.push(("HOME".into(), home.to_string_lossy().into_owned()));
        }
        env
    }

    /// Runs a project command in the folder with the folder's environment (and nothing else of the
    /// server's but the allow-list and the names the configuration passes through).
    pub fn run(
        &self,
        command: &str,
        cfg: &ProjectConfig,
        timeout: Option<Duration>,
    ) -> Result<CommandOutcome> {
        // Where the project runs nothing, `exec_permit` says so: there is nothing to approve.
        if self.p.runs_commands() {
            self.p.require_trust(cfg)?;
        }
        let dir = self.path();
        self.p.run_project_shell(&RunSpec {
            permit: self.p.exec_permit()?,
            command,
            dir: &dir,
            env: &self.command_env(cfg),
            passthrough: &cfg.commands.env_passthrough,
            timeout,
            pid_dir: Some(dir.join(".jig").join(PID_DIR)),
            cancel: (self.card.id == crate::verify::VERIFY_ID).then_some(&self.p.ext.verify.cancel),
        })
    }

    /// The paths of `manifest` the folder's rules ignore, among those that differ from `against`.
    pub fn ignored_differences(
        &self,
        manifest: &Manifest,
        against: &Manifest,
    ) -> Result<Vec<RelPath>> {
        let differing: Vec<&RelPath> = manifest
            .entries
            .iter()
            .filter(|(p, e)| against.get(p) != Some(*e))
            .map(|(p, _)| p)
            .collect();
        ignored_among(&self.path(), differing)
    }

    /// Writes `.jig/env` and `.jig/folder.json`.
    pub fn write_env_files(&self, cfg: &ProjectConfig) -> Result<()> {
        let dir = self.path().join(".jig");
        std::fs::create_dir_all(&dir)?;
        let env: String = self
            .env(cfg)
            .iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect();
        write_atomic(&dir.join("env"), env.as_bytes(), WriteOptions::default())?;
        let mut info = serde_json::json!({
            "folder": self.card.id,
            "project": self.card.project,
            "trunk": self.p.trunk(),
            "slot": self.card.slot,
            "home": self.p.home.to_string_lossy(),
            "socket": self.p.socket_path().to_string_lossy(),
        });
        if self.card.main {
            info["main"] = serde_json::json!(true);
            info["main_token"] = serde_json::json!(self.card.main_token);
        }
        // A sub-agent's folder names its agent: the folder is the identity when the environment is not (P14).
        if self.card.lineage.parent.is_some()
            && let Some(agent) = &self.card.agent
        {
            info["agent"] = serde_json::json!(agent);
            info["parent_folder"] = serde_json::json!(self.card.lineage.parent);
        }
        write_atomic(
            &dir.join("folder.json"),
            &serde_json::to_vec_pretty(&info)?,
            WriteOptions::default(),
        )?;
        Ok(())
    }

    /// Writes a generated `.ignore` (which ignores itself) when the folder has none and the trunk does not track one.
    pub fn write_ignore(&self, cfg: &ProjectConfig, tip: &Manifest) -> Result<()> {
        let path = self.path().join(".ignore");
        let ignore_name = RelPath::new(".ignore")?;
        if std::fs::symlink_metadata(&path).is_ok() || tip.get(&ignore_name).is_some() {
            return Ok(());
        }
        // A file jig writes.
        // lang:end
        let mut text = String::from("# Generado por jig; no entra al tronco.\n/.ignore\n");
        // lang:begin
        for excluded in cfg.template_exclude()? {
            let tracked = tip.entries.keys().any(|p| p.starts_with(&excluded));
            if !tracked {
                text.push_str(&format!("/{}\n", excluded.as_str()));
            }
        }
        write_atomic(&path, text.as_bytes(), WriteOptions::default())?;
        Ok(())
    }
}
// lang:end

#[cfg(test)]
mod tests {
    use super::*;

    /// A project with one free folder card, in a temporary home.
    fn project_with_folder() -> (tempfile::TempDir, tempfile::TempDir, Project, String) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = Store::create(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        let path = work.path().join("p-01");
        std::fs::create_dir_all(&path).unwrap();
        let card = FolderCard {
            id: "p-01".into(),
            project: "p".into(),
            path: path.to_string_lossy().into_owned(),
            state: FolderState::Free,
            task: None,
            agent: None,
            model: None,
            human: None,
            responsible: None,
            graft: None,
            agent_explicit: false,
            base: project.store.put_manifest(&Manifest::new()).unwrap(),
            base_tx: 0,
            slot: 1,
            photos: Vec::new(),
            next_photo: 1,
            landed_tx: 0,
            queued: Vec::new(),
            created_unix_ms: 0,
            pending: None,
            task_started_ms: None,
            for_request_ms: None,
            clone_mode: None,
            marked: Vec::new(),
            lineage: Default::default(),
            main: false,
            follow: false,
            main_token: None,
        };
        project.store.sync_blobs().unwrap();
        card.save(&project.cards_dir()).unwrap();
        (home, work, project, "p-01".into())
    }

    #[test]
    fn the_stat_cache_is_rewritten_only_when_much_of_it_changed() {
        let (_h, _w, project, id) = project_with_folder();
        let file = project.cache_dir().join(format!("{id}.json"));
        let written = || std::fs::read(&file).unwrap();
        let edit = |ctx: &mut FolderCtx<'_>, from: usize, to: usize, text: &str| -> Result<()> {
            for i in from..to {
                std::fs::write(ctx.path().join(format!("f{i}.txt")), format!("{text} {i}"))?;
            }
            ctx.scan().map(drop)
        };
        // A file written moments before a scan is read again by a later one, which marks its entry
        // as settled: that is a change too, and on a slow disk it happens at the next scan. So
        // the counts below start from a cache with nothing left to settle.
        let settled = || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            project
                .with_folder(&id, |ctx| ctx.scan().map(drop))
                .unwrap();
            project.save_folder_caches();
            written()
        };
        project
            .with_folder(&id, |ctx| edit(ctx, 0, 100, "first"))
            .unwrap();
        let first = settled();
        project
            .with_folder(&id, |ctx| edit(ctx, 0, 3, "second"))
            .unwrap();
        project.release_folder_caches();
        assert_eq!(project.folder_caches_held(), 0);
        assert!(written() == first, "a few changes do not rewrite it");
        project
            .with_folder(&id, |ctx| edit(ctx, 0, 90, "third"))
            .unwrap();
        assert!(written() != first, "many do");
        let third = settled();
        project
            .with_folder(&id, |ctx| edit(ctx, 0, 1, "fourth"))
            .unwrap();
        assert!(written() == third);
        project.save_folder_caches();
        assert!(
            written() != third,
            "a server that stops writes what is left"
        );
    }

    #[test]
    fn a_photo_of_some_paths_leaves_the_rest_for_status_and_land_to_see() {
        let (_h, _w, project, id) = project_with_folder();
        let listed = RelPath::new("a.txt").unwrap();
        let unlisted = RelPath::new("b.txt").unwrap();
        project
            .with_folder(&id, |ctx| {
                let dir = ctx.path();
                std::fs::write(dir.join("a.txt"), "1\n")?;
                std::fs::write(dir.join("b.txt"), "1\n")?;
                ctx.card.state = FolderState::Busy;
                ctx.card.task = Some("t".into());
                ctx.save()?;
                std::thread::sleep(Duration::from_millis(200));
                ctx.photo("t")?;
                std::fs::write(dir.join("a.txt"), "second\n")?;
                std::fs::write(dir.join("b.txt"), "second\n")?;
                let photo = ctx.photo_of("t", std::slice::from_ref(&listed))?.manifest;
                assert_eq!(photo.get(&listed).unwrap().hash, Hash::of(b"second\n"));
                assert_eq!(photo.get(&unlisted).unwrap().hash, Hash::of(b"1\n"));
                Ok(())
            })
            .unwrap();
        let status = project.status(&id, None, true).unwrap();
        assert_eq!(status["draft"]["total"], 2, "{status}");
        project
            .land("r1", &id, None, "all of it", false, false)
            .unwrap();
        let tip = project.store.tip_manifest().unwrap().1;
        assert_eq!(tip.get(&unlisted).unwrap().hash, Hash::of(b"second\n"));
    }

    #[test]
    fn a_sync_with_nothing_new_looks_at_the_folder_once() {
        let (_h, _w, project, id) = project_with_folder();
        project
            .with_folder(&id, |ctx| {
                std::fs::write(ctx.path().join("a.txt"), "mine")?;
                ctx.card.state = FolderState::Busy;
                ctx.card.task = Some("t".into());
                ctx.save()
            })
            .unwrap();
        let first = project.sync(&id, None, false).unwrap();
        let card = || std::fs::read(project.cards_dir().join(format!("{id}.json"))).unwrap();
        let before = card();
        let reads = project.store.manifest_reads();
        SCANS.with(|n| n.set(0));
        REBASES.with(|n| n.set(0));
        let answer = project.sync(&id, None, false).unwrap();
        assert_eq!(answer["draft"], 1);
        assert_eq!(answer, first);
        assert_eq!(SCANS.with(std::cell::Cell::get), 1);
        assert_eq!(REBASES.with(std::cell::Cell::get), 0, "nothing to bring");
        assert_eq!(project.store.manifest_reads(), reads);
        assert!(card() == before, "the card is as it was");
    }

    #[test]
    fn a_write_does_not_read_back_the_manifests_it_was_given() {
        let (_h, _w, project, id) = project_with_folder();
        let mut to = Manifest::new();
        to.entries.insert(
            RelPath::new("a.txt").unwrap(),
            jig_types::Entry {
                mode: None,
                kind: jig_types::EntryKind::File { executable: false },
                hash: project.store.put_bytes(b"trunk\n").unwrap(),
                size: 6,
            },
        );
        let hash = project.store.put_manifest(&to).unwrap();
        project
            .with_folder(&id, |ctx| {
                // Both parsed already, so that only what reads from disk on purpose counts.
                project.store.manifest_shared(&hash)?;
                project.store.manifest_shared(&ctx.card.base)?;
                let reads = project.store.manifest_reads();
                let known = StoredAs {
                    from: Some(ctx.card.base),
                    to: Some(hash),
                };
                let out = ctx.rebase_apply_stored(&Manifest::new(), &to, &to, TxId(0), known)?;
                assert_eq!(project.store.manifest_reads(), reads);
                assert_eq!(out.written.len(), 1);
                assert_eq!((ctx.card.base, ctx.card.base_tx), (hash, 0));
                assert!(ctx.card.pending.is_none());
                assert_eq!(std::fs::read(ctx.path().join("a.txt"))?, b"trunk\n");
                Ok(())
            })
            .unwrap();
        assert_eq!(
            FolderCard::load(&project.cards_dir(), &id).unwrap().base,
            hash
        );
    }

    #[test]
    fn saving_a_card_first_makes_durable_every_content_it_refers_to() {
        let (_h, _w, project, id) = project_with_folder();
        project
            .with_folder(&id, |ctx| {
                std::fs::write(ctx.path().join("a.txt"), "first").unwrap();
                ctx.scan()?;
                assert!(
                    project.store.blobs().pending_count() == 0,
                    "a scan leaves nothing unflushed behind its cache"
                );
                std::fs::write(ctx.path().join("b.txt"), "second").unwrap();
                // A bare blob nobody flushed yet: saving the card must flush it first.
                project
                    .store
                    .put_bytes(b"pending until the card is saved")?;
                assert_eq!(project.store.blobs().pending_count(), 1);
                ctx.save()?;
                assert_eq!(project.store.blobs().pending_count(), 0);
                Ok(())
            })
            .unwrap();
        let counters = project.store.blobs().counters();
        assert_eq!(counters.published, counters.flushed);
    }

    #[test]
    fn every_card_save_reaches_the_disk() {
        let (_h, _w, project, id) = project_with_folder();
        project
            .with_folder(&id, |ctx| {
                let before = jig_fs::drive_flushes();
                ctx.save()?;
                assert!(jig_fs::drive_flushes() > before);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_blob_is_synced_before_it_takes_its_name() {
        let (_h, _w, project, _id) = project_with_folder();
        let before = jig_fs::submitted_syncs();
        project.store.put_bytes(b"synced, then renamed").unwrap();
        assert!(jig_fs::submitted_syncs() > before);
    }

    #[test]
    fn start_up_recovery_removes_abandoned_creations_and_frees_reserved_folders() {
        let (_h, work, project, id) = project_with_folder();
        let mut reserved = FolderCard::load(&project.cards_dir(), &id).unwrap();
        reserved.state = FolderState::Assigning;
        reserved.task = Some("a medias".into());
        reserved.agent = Some("a1".into());
        reserved.agent_explicit = true;
        reserved.save(&project.cards_dir()).unwrap();

        let mut half = reserved.clone();
        half.id = "p-02".into();
        half.slot = 2;
        half.state = FolderState::Creating;
        half.path = work.path().join("p-02").to_string_lossy().into_owned();
        std::fs::create_dir_all(&half.path).unwrap();
        half.save(&project.cards_dir()).unwrap();

        assert_eq!(project.recover_reservations().unwrap(), (1, 1));
        let back = FolderCard::load(&project.cards_dir(), &id).unwrap();
        assert_eq!(back.state, FolderState::Free);
        assert_eq!(
            (back.task, back.agent, back.agent_explicit),
            (None, None, false)
        );
        assert!(!Path::new(&half.path).exists());
        assert!(FolderCard::load(&project.cards_dir(), "p-02").is_err());
        assert_eq!(project.recover_reservations().unwrap(), (0, 0));
    }

    /// Adds the empty trunk `otro`.
    fn second_trunk(store: &Store) {
        let meta = jig_store::TrunkMeta {
            name: "otro".into(),
            purpose: "prueba".into(),
            origin_trunk: jig_types::trunk::PRINCIPAL.into(),
            origin_tx: 0,
            created_by: None,
            created_unix_ms: 0,
            keep: false,
            closed_unix_ms: None,
            closed_reason: None,
            grafted_to: None,
            warned_unix_ms: None,
        };
        let first = jig_types::TxRecord {
            by_verifier: false,
            id: TxId(1),
            parent: TxId(0),
            manifest: store.put_manifest(&Manifest::new()).unwrap(),
            changes: Vec::new(),
            kind: jig_types::TxKind::Import,
            motive: "prueba".into(),
            task: String::new(),
            author: jig_types::Author {
                agent: "prueba".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 0,
            dossier: Default::default(),
        };
        store.sync_blobs().unwrap();
        store.create_trunk(&meta, &first).unwrap();
    }

    /// `writers` threads per field change `public` and the quota at once, through two instances of
    /// one store (its two trunks). Every writer ends on the same value, so the final state is known.
    fn settings_race(writers: usize) {
        const ROUNDS: usize = 200;
        const LAST_QUOTA: u64 = 1 << 40;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        second_trunk(&Store::create(home.path(), "p").unwrap());
        let open = || {
            let a = Project::open(home.path(), work.path(), "p").unwrap();
            let b = a.open_trunk_instance("otro").unwrap();
            (a, b)
        };
        let (a, b) = open();
        let file = a.store.root_dir().join("server.json");
        let on_disk = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap()
        };
        std::thread::scope(|scope| {
            for n in 0..writers {
                let (mine, other) = if n % 2 == 0 { (&a, &b) } else { (&b, &a) };
                scope.spawn(move || {
                    for i in 0..ROUNDS {
                        let value = i % 2 == 1;
                        mine.set_public(value).unwrap();
                        // Alone on its field, a writer must find what it just wrote.
                        if writers == 1 {
                            assert_eq!(on_disk()["public"].as_bool().unwrap_or(false), value);
                            assert_eq!(mine.is_public(), value);
                        }
                    }
                });
                scope.spawn(move || {
                    for i in 0..ROUNDS {
                        let value = (i % 2 == 1).then_some(LAST_QUOTA);
                        other.set_quota(value).unwrap();
                        if writers == 1 {
                            assert_eq!(on_disk()["quota_bytes"].as_u64(), value);
                        }
                    }
                });
            }
        });
        let in_memory = |p: &Project| (p.is_public(), p.quota_bytes().unwrap());
        let last = (true, Some(LAST_QUOTA));
        assert_eq!(on_disk()["public"].as_bool(), Some(true));
        assert_eq!(on_disk()["quota_bytes"].as_u64(), Some(LAST_QUOTA));
        assert_eq!(in_memory(&a), last);
        assert_eq!(in_memory(&b), last);
        // Closed and opened again from disk, as after a restart.
        drop((a, b));
        let (a, b) = open();
        assert_eq!(in_memory(&a), last);
        assert_eq!(in_memory(&b), last);
    }

    #[test]
    fn concurrent_settings_writers_never_undo_each_other() {
        settings_race(1);
    }

    #[test]
    fn many_concurrent_settings_writers_end_on_what_they_wrote() {
        settings_race(4);
    }
}

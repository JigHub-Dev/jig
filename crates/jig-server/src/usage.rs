//! What a project takes on disk (`usage`) and the limit somebody outside puts on it
//! (`project_quota`). jig does not charge or decide the number: it refuses a `land` over it.

// lang:begin

use crate::card::AUTO_REASON;
use jig_types::{msg, tr};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jig_store::{Store, Trial};
use jig_types::{Change, ChangeOp, EntryKind, ErrorCode, Hash, JigError, Manifest, TxRecord};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gc::GcState;
use crate::project::{FolderCtx, Project};
use crate::server::Server;
use crate::util::{Args, Result, lock};

const MB: u64 = 1 << 20;

/// `[intake]` of `jigd.toml`: the most new content one operation may bring in.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Intake {
    /// Megabytes of new content one `land` may bring.
    pub land_max_mb: u64,
    /// Megabytes of new content one `import`, `git_import` or `project_create` may bring.
    pub import_max_mb: u64,
    /// The only directories a caller without `admin` may import from (none: only `https`).
    pub import_roots: Vec<std::path::PathBuf>,
    /// Seconds a `git_import` may take to copy its source and read its history.
    pub import_timeout_s: u64,
    /// The quota a project starts with when it is imported or created without `quota_bytes` (0:
    /// none). A caller without `admin` can ask for less, never for more.
    /// Left out, only the projects made over the network start with one ([`NETWORK_QUOTA_MB`]). An
    /// explicit 0 is no default quota for anybody; an identity with a cap in bytes
    /// (`[net.limits] projects_quota_gb`) must then ask for one, or it is refused.
    pub new_project_quota_mb: Option<u64>,
    /// Entries (files, links, empty directories) the tree of one commit may hold in an import or a
    /// `git_push`.
    pub entries_per_commit: u64,
    /// The entries all the commits of one import or `git_push` change together (added, modified or
    /// deleted from the parent).
    pub changes_per_import: u64,
    /// Commits one `git_push` may bring.
    pub push_commits: u64,
    /// Megabytes of memory each `git` started for a request may use.
    pub git_memory_mb: u64,
    /// Seconds of CPU each of them may use.
    pub git_cpu_s: u64,
    /// Megabytes the biggest file one of them writes may have.
    pub git_file_mb: u64,
    /// How willing the Linux out-of-memory killer is to pick one of them before jigd (0 to 1000).
    pub git_oom_score_adj: i32,
    /// Megabytes one file of an uploaded Git history may have.
    pub git_blob_max_mb: u64,
    /// Uploads one identity may have being applied at once (0: no limit).
    pub apply_per_identity: u64,
    /// Uploads being applied at once, of everybody (0: no limit).
    pub apply_max: u64,
    /// Seconds a bundle that went over a limit is refused up front (0: never).
    pub refused_upload_s: u64,
    /// Seconds what a history upload left waiting is kept without being used.
    pub history_upload_ttl_s: u64,
    /// Contents one upload of history may hold: Git objects and the history file. The memory of
    /// `jigd` grows with them while they are applied, about 1.1 KB each.
    pub history_objects_max: u64,
    /// While this file exists no upload is taken: whoever watches the disk makes it.
    pub disk_full_file: Option<std::path::PathBuf>,
    /// Megabytes a history on its way in may take over the quota of its project, at least.
    pub staging_slack_mb: u64,
    /// Megabytes the waiting uploads of one identity may take together. Left out: its cap in bytes
    /// for projects (`[net.limits] projects_quota_gb`), when it has one.
    pub history_pending_per_identity_mb: Option<u64>,
    /// `[net] import_allow_private`: whether `git_import` from the network may reach addresses that
    /// are not public.
    #[serde(skip)]
    pub import_allow_private: bool,
    /// `[quota]`, a table of its own.
    #[serde(skip)]
    pub quota: EntryQuota,
}

/// `[quota]` of `jigd.toml`: what a file costs a project besides its bytes.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EntryQuota {
    /// Bytes of the project quota every entry (file, link, empty directory) of a trunk's tip takes
    /// (0: none). Without it empty files are free.
    pub entry_min_bytes: u64,
    /// The most entries the tips of all the trunks of a project may hold together (0: no limit).
    pub files_per_project: u64,
}

impl Default for EntryQuota {
    fn default() -> EntryQuota {
        EntryQuota {
            entry_min_bytes: 256,
            files_per_project: 1_000_000,
        }
    }
}

/// What bounds the trees and commits of an import or a push.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TreeCaps {
    pub per_commit: u64,
    pub total_changes: u64,
    pub push_commits: u64,
    /// `[quota] files_per_project` (0: no limit).
    pub files: u64,
}

impl TreeCaps {
    /// The most changes of one commit read into memory: a whole tree deleted and another added.
    pub(crate) fn max_changes(&self) -> usize {
        usize::try_from(self.per_commit.saturating_mul(2).saturating_add(1000))
            .unwrap_or(usize::MAX)
    }

    /// Refuses a commit whose tree holds `entries`.
    pub(crate) fn check_commit(&self, entries: u64) -> Result<()> {
        if entries <= self.per_commit {
            return Ok(());
        }
        let max = self.per_commit;
        Err(JigError::invalid(tr!(
                es: "el árbol trae más de {max} entradas, que es el tope de este servidor por confirmación",
                en: "the tree has more than {max} entries, this server's limit per commit"
        ))
        .with_details(json!({"reason": "too_many_entries", "max": max})))
    }

    /// Refuses when the commits seen so far change `changes` entries.
    pub(crate) fn check_total(&self, changes: u64) -> Result<()> {
        if changes <= self.total_changes {
            return Ok(());
        }
        let max = self.total_changes;
        Err(JigError::invalid(tr!(
                es: "las confirmaciones cambian en total más de {max} entradas ([intake] changes_per_import de jigd.toml): trae menos confirmaciones a la vez, importa sin historia o sube el tope",
                en: "the commits change more than {max} entries in total ([intake] changes_per_import in jigd.toml): bring fewer commits at once, import without history or raise the limit"
        ))
        .with_details(json!({"reason": "too_many_changes_total", "max": max})))
    }
}

/// The quota of a project made over the network when `[intake]` does not say.
pub(crate) const NETWORK_QUOTA_MB: u64 = 10 * 1024;

impl Default for Intake {
    fn default() -> Intake {
        Intake {
            land_max_mb: 256,
            import_max_mb: 2048,
            import_roots: Vec::new(),
            import_timeout_s: 1800,
            new_project_quota_mb: None,
            entries_per_commit: 200_000,
            changes_per_import: 5_000_000,
            push_commits: 10_000,
            // One history at a time on the whole server: the others wait for their turn.
            git_memory_mb: 400,
            git_cpu_s: 600,
            git_file_mb: 2048,
            git_oom_score_adj: 900,
            git_blob_max_mb: 64,
            apply_per_identity: 1,
            apply_max: 1,
            refused_upload_s: 3600,
            history_upload_ttl_s: 86_400,
            history_objects_max: 200_000,
            disk_full_file: None,
            staging_slack_mb: 512,
            history_pending_per_identity_mb: None,
            import_allow_private: false,
            quota: EntryQuota::default(),
        }
    }
}

impl crate::server::Server {
    /// The upload caps in effect, as `ping` announces them. `max_file_bytes` is the default of
    /// `[land]`: a project's `jig.toml` may say another. `files_per_project` 0 is no cap.
    pub(crate) fn limits(&self) -> Value {
        json!({
            "land_max_mb": self.intake.land_max_mb,
            "land_max_bytes": self.intake.land_max(),
            "max_file_bytes": crate::landfilter::DEFAULT_MAX_FILE_BYTES,
            "push_commits": self.intake.push_commits,
            "files_per_project": self.intake.quota.files_per_project,
            "history_objects_max": self.intake.history_objects_max,
            "import_max_bytes": self.intake.import_max(),
        })
    }
}

impl Intake {
    pub(crate) fn staging_slack(&self) -> u64 {
        self.staging_slack_mb.saturating_mul(MB)
    }

    /// Puts `[quota]` on the contents of a project.
    pub(crate) fn apply_entry_rules(&self, blobs: &jig_store::BlobStore) {
        blobs.set_entry_rules(self.quota.entry_min_bytes, self.quota.files_per_project);
    }

    pub(crate) fn tree_caps(&self) -> TreeCaps {
        TreeCaps {
            per_commit: self.entries_per_commit,
            total_changes: self.changes_per_import,
            push_commits: self.push_commits,
            files: self.quota.files_per_project,
        }
    }

    pub(crate) fn land_max(&self) -> u64 {
        self.land_max_mb.saturating_mul(MB)
    }

    pub(crate) fn import_max(&self) -> u64 {
        self.import_max_mb.saturating_mul(MB)
    }

    pub(crate) fn new_project_quota(&self) -> Option<u64> {
        self.new_project_quota_mb
            .filter(|mb| *mb > 0)
            .map(|mb| mb.saturating_mul(MB))
    }
}

/// What `history_objects_max` may say. Under a thousand no history of any use fits. Over ten
/// million, `jigd` would ask for some 11 GB of memory to apply one: a slip of the hand.
const HISTORY_OBJECTS: std::ops::RangeInclusive<u64> = 1_000..=10_000_000;

/// `[intake]` of `<home>/jigd.toml` (or `explicit`); the defaults when there is no file or table.
pub fn load_intake(home: &Path, explicit: Option<&Path>) -> Result<Intake> {
    let path = explicit.map_or_else(
        || home.join(crate::util::NET_CONFIG_FILE),
        Path::to_path_buf,
    );
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(Intake::default());
        }
        Err(e) => return Err(e.into()),
    };
    #[derive(Deserialize)]
    struct File {
        #[serde(default)]
        intake: Intake,
        #[serde(default)]
        net: Net,
        #[serde(default)]
        quota: EntryQuota,
    }
    #[derive(Deserialize, Default)]
    struct Net {
        #[serde(default)]
        import_allow_private: bool,
    }
    let file: File = toml::from_str(&text)
        .map_err(|e| JigError::invalid(format!("jigd.toml [intake]: {}", e.message())))?;
    let mut intake = file.intake;
    intake.import_allow_private = file.net.import_allow_private;
    intake.quota = file.quota;
    let objects = intake.history_objects_max;
    if !HISTORY_OBJECTS.contains(&objects) {
        let (least, most) = (HISTORY_OBJECTS.start(), HISTORY_OBJECTS.end());
        return Err(JigError::invalid(
            tr!(es: "jigd.toml: [intake] history_objects_max = {objects} no vale: va de {least} a {most} (sin él, 200000)", en: "jigd.toml: [intake] history_objects_max = {objects} is not valid: it goes from {least} to {most} (without it, 200000)"),
        ));
    }
    Ok(intake)
}

impl crate::server::Server {
    /// `QuotaExceeded` (`disk_full`) while `[intake] disk_full_file` exists.
    pub(crate) fn refuse_disk_full(&self) -> Result<()> {
        if !(self.intake.disk_full_file.as_ref()).is_some_and(|f| f.exists()) {
            return Ok(());
        }
        Err(JigError::new(
            ErrorCode::QuotaExceeded,
            msg!(
                es: "el disco del servidor está casi lleno: no admite subidas por ahora",
                en: "the server's disk is almost full: no uploads for now"
            )
            .get(),
        )
        .with_details(json!({"reason": "disk_full"})))
    }

    /// `QuotaExceeded` (`pending_uploads`) when `more` bytes would take what the identity of the
    /// request has waiting, in all its rooms, over its limit.
    pub(crate) fn check_pending_uploads(&self, args: &Args<'_>, more: u64) -> Result<()> {
        let max = (self.intake.history_pending_per_identity_mb)
            .map(|mb| mb.saturating_mul(MB))
            .or_else(|| args.0["owner_caps"]["bytes"].as_u64());
        let Some(max) = max else {
            return Ok(());
        };
        let waiting = crate::history::owner_waiting_bytes(&self.home, args);
        if waiting.saturating_add(more) <= max {
            return Ok(());
        }
        Err(JigError::new(
            ErrorCode::QuotaExceeded,
            tr!(
                    es: "tus subidas a medias ocupan {waiting} bytes y su tope es {max}: termínalas o espera a que caduquen",
                    en: "your unfinished uploads take {waiting} bytes and their limit is {max}: finish them or wait for them to expire"
            ),
        )
        .with_details(json!({"reason": "pending_uploads", "waiting_bytes": waiting, "max": max})))
    }
}

thread_local! {
    static DRAFT_LEFT: Cell<Option<String>> = const { Cell::new(None) };
}

/// The folder whose refused draft this thread left in place since the last call.
pub(crate) fn take_draft_left() -> Option<String> {
    DRAFT_LEFT.take()
}

/// Whether `e` says the content was not stored for lack of room.
pub(crate) fn refused_for_room(e: &JigError) -> bool {
    e.code == ErrorCode::QuotaExceeded || e.details["reason"] == "land_too_large"
}

impl Project {
    /// Runs an operation that only looks at a folder (or brings the trunk into it) so that a full
    /// project does not refuse it: what did not fit is stored while it runs and taken back after.
    pub(crate) fn even_when_full<T>(
        &self,
        folder: &str,
        f: impl Fn(&mut FolderCtx<'_>) -> Result<T>,
    ) -> Result<T> {
        let first = Trial::new(false);
        match first.run(|| self.with_folder(folder, &f)) {
            Err(e) if e.code == ErrorCode::QuotaExceeded => {
                let look = Trial::new(true);
                let out = look.run(|| self.with_folder(folder, &f));
                let mut stored = first.stored();
                stored.extend(look.stored());
                self.forget_refused(folder, stored, false);
                out
            }
            other => other,
        }
    }

    /// Takes back what a refused operation on `folder` stored: the photos that name it, the stat
    /// cache and the contents. With `draft` (a refused `land`) the whole draft of the last photo goes
    /// too; its files stay in the folder. Never fails the operation: what is left is for `gc`.
    /// Automatic photos stay: they go only by age and, the oldest first, to make room. While the
    /// project has some, the draft waits for the order to be asked again with room
    /// ([`take_draft_left`]).
    pub(crate) fn forget_refused(&self, folder: &str, stored: Vec<Hash>, draft: bool) {
        let mut draft = draft;
        if draft && self.has_automatic_photos() {
            DRAFT_LEFT.set(Some(folder.to_string()));
            draft = false;
        }
        self.forget_stored(folder, stored, draft);
    }

    /// The draft of a refused `land` that no dropped photo could make room for.
    pub(crate) fn forget_draft(&self, folder: &str) {
        self.forget_stored(folder, Vec::new(), true);
    }

    fn has_automatic_photos(&self) -> bool {
        let automatic = |p: &Project| {
            (p.list_cards().unwrap_or_default().iter())
                .any(|c| c.photos.iter().any(|p| p.reason == AUTO_REASON))
        };
        automatic(self) || self.other_trunks().iter().any(|p| automatic(p))
    }

    fn forget_stored(&self, folder: &str, stored: Vec<Hash>, draft: bool) {
        let done = (|| -> Result<()> {
            self.store.sync_blobs()?;
            let mut gone: HashSet<Hash> = stored.into_iter().collect();
            self.with_folder(folder, |ctx| {
                if draft && let Some(last) = ctx.card.photos.last() {
                    let photo = self.store.read_manifest(&last.manifest)?;
                    gone.extend(photo.entries.values().map(|e| e.hash));
                }
                let (_, tip) = self.store.tip_manifest_shared()?;
                for entry in ctx.base()?.entries.values().chain(tip.entries.values()) {
                    gone.remove(&entry.hash);
                }
                let mut photos = Vec::new();
                ctx.card.photos.retain(|p| {
                    if p.reason == AUTO_REASON {
                        return true;
                    }
                    let names = gone.contains(&p.manifest)
                        || self
                            .store
                            .read_manifest(&p.manifest)
                            .is_ok_and(|m| m.entries.values().any(|e| gone.contains(&e.hash)));
                    if names {
                        photos.push(p.manifest);
                    }
                    !names
                });
                gone.extend(photos);
                ctx.forget_scan();
                ctx.save()
            })?;
            self.sweep(&gone)
        })();
        if let Err(e) = done {
            // lang:end
            eprintln!(
                "jig: no se pudo recoger lo rechazado en {folder}: {}",
                e.message
            );
            // lang:begin
        }
    }

    /// Puts the limit of the project on its store, which refuses new content past it. What is known
    /// to be garbage does not count against the project.
    pub(crate) fn apply_quota(&self) {
        // Read and applied under the lock of `server.json`, so an older limit never lands last.
        let _write = lock(&self.settings.write);
        let quota = self.quota_bytes().ok().flatten();
        let garbage = GcState::read(self.store.root_dir()).unreferenced_bytes;
        self.store
            .blobs()
            .set_ceiling(quota.map(|q| q.saturating_add(garbage)));
    }

    /// What counts against the quota: the contents on disk that are not known to be garbage, the
    /// uploads that wait for their `land`, the Git mirrors, the records and the minimum of every
    /// entry. Without `exact` the mirrors may be a remembered size, and the uploads something more
    /// than they are: only [`over`] asks for that.
    fn used_bytes(&self, exact: bool) -> u64 {
        let waiting = match exact {
            true => crate::uploads::waiting_contents(&self.home, self),
            false => crate::uploads::waiting_at_most(&self.home, self),
        };
        let (usage, unreferenced) = self.disk();
        let mirrors = match exact {
            true => crate::lifecycle::bytes_below(&self.mirrors()),
            false => remembered_below(&self.mirrors()),
        };
        (usage.loose_bytes + usage.pack_bytes)
            .saturating_sub(unreferenced)
            .saturating_add(waiting)
            .saturating_add(mirrors)
            .saturating_add(self.store.blobs().entry_charge())
            .saturating_add(record_bytes(self.store.root_dir()))
    }

    /// `InvalidArgument` (`land_too_large`) when what `changes` adds over `base` is more than one
    /// `land` may bring.
    pub(crate) fn check_land_size(&self, base: &Manifest, changes: &[Change]) -> Result<()> {
        let known: HashSet<Hash> = base.entries.values().map(|e| e.hash).collect();
        let new: BTreeMap<Hash, u64> = changes
            .iter()
            .filter_map(|c| match &c.op {
                ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e),
                ChangeOp::Delete(_) => None,
            })
            .filter(|e| !known.contains(&e.hash))
            .map(|e| (e.hash, e.size))
            .collect();
        let bytes: u64 = new.values().sum();
        let max = self.land_max.load(Ordering::Relaxed);
        if bytes <= max {
            return Ok(());
        }
        Err(JigError::invalid(tr!(
                es: "este land trae {bytes} bytes de contenido nuevo y el máximo por land es {max} ([intake] land_max_mb de jigd.toml); tu trabajo sigue en la carpeta: quita lo que no sea código o entra por partes (jig land --paths)",
                en: "this land brings {bytes} bytes of new content and the maximum per land is {max} ([intake] land_max_mb in jigd.toml); your work is still in the folder: remove what is not code or land in parts (jig land --paths)"
        ))
        .with_details(json!({"reason": "land_too_large", "new_bytes": bytes, "max_bytes": max})).with_next("jig land --paths <ruta>"))
    }

    /// Bytes on disk, and of them the ones a collection is known to be able to free.
    fn disk(&self) -> (jig_store::BlobUsage, u64) {
        let usage = self.store.blobs().usage();
        let unreferenced = GcState::read(self.store.root_dir()).unreferenced_bytes;
        (usage, unreferenced)
    }

    /// Bytes of the files of the tip; read once per tip.
    fn tip_bytes(&self) -> Result<(u64, u64)> {
        let tip = self.store.tip().0;
        let mut cached = lock(&self.tip_size);
        if let Some((at, bytes)) = *cached
            && at == tip
        {
            return Ok((tip, bytes));
        }
        let (at, manifest) = self.store.tip_manifest_shared()?;
        let bytes = manifest
            .entries
            .values()
            .filter(|e| e.kind != EntryKind::Dir)
            .map(|e| e.size)
            .sum();
        *cached = Some((at.0, bytes));
        Ok((at.0, bytes))
    }

    /// `usage`: what the project takes, without walking the disk on every call.
    pub(crate) fn usage_view(&self) -> Result<Value> {
        let (usage, unreferenced) = self.disk();
        let (tip, tip_bytes) = self.tip_bytes()?;
        Ok(json!({
            "project": self.name,
            "bytes": usage.loose_bytes + usage.pack_bytes,
            "loose_bytes": usage.loose_bytes,
            "loose_count": usage.loose_count,
            "pack_bytes": usage.pack_bytes,
            "packs": usage.packs,
            "unreferenced_bytes": unreferenced,
            "recoverable_bytes": usage.loose_bytes + unreferenced,
            "upload_bytes": crate::uploads::waiting_bytes(&self.home, self),
            "mirror_bytes": crate::lifecycle::bytes_below(&self.mirrors()),
            "record_bytes": record_bytes(self.store.root_dir()),
            "used_bytes": self.used_bytes(true),
            "changes": tip,
            "tip_bytes": tip_bytes,
            "entries": self.store.blobs().entries(),
            "entry_bytes": self.store.blobs().entry_charge(),
            "quota_bytes": self.quota_bytes()?,
        }))
    }

    /// `QuotaExceeded` when the project takes more than its limit, not counting what is known to be
    /// garbage.
    pub(crate) fn check_quota(&self) -> Result<()> {
        self.check_quota_with(0)
    }

    /// The bytes that still fit under the limit of the project (`u64::MAX`: no limit).
    pub(crate) fn quota_left(&self) -> Result<u64> {
        let Some(quota) = self.quota_bytes()? else {
            return Ok(u64::MAX);
        };
        Ok(quota.saturating_sub(self.used_bytes(true)))
    }

    /// Like [`Project::check_quota`] counting `extra` bytes about to be written. Uploads that wait
    /// for their `land` count too: otherwise naming none of them would fill the disk.
    pub(crate) fn check_quota_with(&self, extra: u64) -> Result<()> {
        let Some(quota) = self.quota_bytes()? else {
            return Ok(());
        };
        // The uploads before the contents: one that enters meanwhile counts twice, never not at all.
        let Some(used) = over(quota, extra, |exact| Ok(self.used_bytes(exact)))? else {
            return Ok(());
        };
        Err(JigError::new(
            ErrorCode::QuotaExceeded,
            tr!(
                    es: "el proyecto ocupa {used} bytes y su tope es {quota}: no admite contenido nuevo. Tu trabajo sigue en la carpeta; pide a quien administra el proyecto que suba el tope (project_quota) o libere espacio, y repite jig land",
                    en: "the project takes {used} bytes and its limit is {quota}: it takes no new content. Your work is still in the folder; ask the project administrator to raise the limit (project_quota) or free space, and run jig land again"
            ),
        )
        .with_details(json!({"used_bytes": used, "quota_bytes": quota})).with_next("jig land"))
    }
}

/// The distance to a limit under which a remembered size is not believed (an eighth of the limit
/// when that is more): a mirror can grow without any of its directories changing only while a
/// file already there is being written.
const TRUSTED_GAP: u64 = 64 * MB;

/// `Some(used)` when `more` bytes over what is used pass `limit`. `used(false)`, which may come from
/// a remembered walk, only ever lets pass what is far from the limit; the rest is counted again, so
/// nothing is refused, or let in near the limit, on a remembered number.
fn over(limit: u64, more: u64, used: impl Fn(bool) -> Result<u64>) -> Result<Option<u64>> {
    let gap = (limit / 8).max(TRUSTED_GAP);
    if limit > gap && used(false)?.saturating_add(more) <= limit - gap {
        return Ok(None);
    }
    let exact = used(true)?;
    Ok((exact.saturating_add(more) > limit).then_some(exact))
}

/// How long a remembered walk is trusted at most.
const WALK_KEPT_FOR: Duration = Duration::from_secs(60);
/// A directory changed this recently may change again without its time moving (file systems keep
/// it in steps): such a walk is not remembered.
const WALK_SETTLE: Duration = Duration::from_secs(2);
/// The most walks remembered, one per project.
const WALKS_MAX: usize = 1024;

struct Walk {
    bytes: u64,
    /// Every directory walked and when it had last changed (`None`: it was not there).
    dirs: Vec<(PathBuf, Option<SystemTime>)>,
    at: Instant,
}

/// The size of the mirrors of each project, by their directory.
///
/// Cap: [`WALKS_MAX`] entries, one per project; a new one that does not fit empties it. An entry is
/// walked again when a directory of it changes, appears or goes (so also when the project is deleted
/// and another takes its name) and after [`WALK_KEPT_FOR`]. Nothing of it is shown to anybody: it
/// only lets pass what is far from its limit ([`over`]); refusals and `usage` walk again.
static WALKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Walk>>>> = LazyLock::new(Default::default);

fn changed_at(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// [`crate::lifecycle::bytes_below`], noting each directory and when it had changed before it was
/// listed.
fn walk_below(dir: &Path, dirs: &mut Vec<(PathBuf, Option<SystemTime>)>) -> u64 {
    dirs.push((dir.to_path_buf(), changed_at(dir)));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => walk_below(&e.path(), dirs),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// `bytes_below(root)` as last walked, while no directory under it has changed: one `stat` per
/// directory instead of listing each and one `stat` per file.
fn remembered_below(root: &Path) -> u64 {
    let kept = lock(&WALKS).get(root).cloned();
    if let Some(walk) = kept
        && walk.at.elapsed() < WALK_KEPT_FOR
        && walk.dirs.iter().all(|(dir, at)| changed_at(dir) == *at)
    {
        return walk.bytes;
    }
    let (at, began) = (Instant::now(), SystemTime::now());
    let mut dirs = Vec::new();
    let bytes = walk_below(root, &mut dirs);
    let settled = dirs.iter().all(|(_, changed)| {
        changed.is_none_or(|c| began.duration_since(c).is_ok_and(|age| age > WALK_SETTLE))
    });
    let mut walks = lock(&WALKS);
    if settled {
        if walks.len() >= WALKS_MAX && !walks.contains_key(root) {
            walks.clear();
        }
        walks.insert(root.to_path_buf(), Arc::new(Walk { bytes, dirs, at }));
    } else {
        walks.remove(root);
    }
    bytes
}

/// The bytes of what a project keeps outside its contents and that grows with each request: the
/// records of every trunk, the notes written afterwards and the markers.
pub(crate) fn record_bytes(root: &Path) -> u64 {
    use crate::lifecycle::bytes_below;
    let trunks: u64 = std::fs::read_dir(root.join("trunks"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|trunk| bytes_below(&trunk.path().join("log")))
        .sum();
    ["log", "dossier", "markers"]
        .iter()
        .map(|dir| bytes_below(&root.join(dir)))
        .sum::<u64>()
        + trunks
}

/// What `records` will add to a log.
pub(crate) fn size_of_records(records: &[TxRecord]) -> Result<u64> {
    // The frame of each record: its length and its checksum, rounded up.
    const FRAME: u64 = 16;
    records.iter().try_fold(0, |sum, record| {
        Ok(sum + serde_json::to_vec(record)?.len() as u64 + FRAME)
    })
}

/// `QuotaExceeded` when a project not yet published cannot hold `records` besides its contents.
pub(crate) fn check_staged_records(staged: &Store, records: &[TxRecord]) -> Result<()> {
    let usage = staged.blobs().usage();
    let used = usage.loose_bytes
        + usage.pack_bytes
        + record_bytes(staged.dir())
        + size_of_records(records)?;
    let quota = staged.blobs().ceiling();
    if used <= quota {
        return Ok(());
    }
    Err(JigError::new(
        ErrorCode::QuotaExceeded,
        tr!(
            es: "lo subido ocupa {used} bytes y el tope del proyecto es {quota}",
            en: "the upload takes {used} bytes and the project limit is {quota}"),
    )
    .with_details(json!({"used_bytes": used, "quota_bytes": quota})))
}

impl Project {
    /// The quota of a history on its way in: what waits of it is not part of the project, and much
    /// of it never will be (trees). The project and all that waits may reach twice the quota, or
    /// `slack` over it (`[intake] staging_slack_mb`); what enters is held to the quota itself.
    pub(crate) fn check_staging_quota(&self, more: u64, slack: u64) -> Result<()> {
        let Some(quota) = self.quota_bytes()? else {
            return Ok(());
        };
        let most = quota.saturating_add(quota.max(slack));
        let Some(used) = over(most, more, |exact| {
            let waiting = crate::history::waiting_bytes(&self.home, self.base_name());
            Ok(self.used_bytes(exact).saturating_add(waiting))
        })?
        else {
            return Ok(());
        };
        Err(JigError::new(
            ErrorCode::QuotaExceeded,
            tr!(
                    es: "el proyecto y lo que espera entrar ocupan {used} bytes, demasiado para su tope ({quota})",
                    en: "the project and what is waiting to land take {used} bytes, too much for its limit ({quota})"
            ),
        )
        .with_details(json!({"used_bytes": used, "quota_bytes": quota})))
    }
}

/// How long the size of the backups of deleted projects is remembered.
const BACKUP_BYTES_FOR: Duration = Duration::from_secs(60);

impl Server {
    /// The last defence of the disk: over the network, content does not enter once what the projects
    /// and the backups of deleted ones take passes `[net.limits] projects_total_quota_gb`, whoever
    /// asks, `all:admin` too. The size of what a `git_push` or an import brings is not known here: the
    /// one that passes the cap enters and the next is refused. A change that only deletes passes.
    pub(crate) fn check_server_room(&self, op: &str, args: &Args<'_>) -> Result<()> {
        let Some(limits) = self.net_limits.get() else {
            return Ok(());
        };
        if !args.flag("over_network") {
            return Ok(());
        }
        // Base64 as bytes, near enough.
        let decoded = |v: &Value| v.as_str().map_or(0, |s| s.len() as u64 / 4 * 3);
        let incoming = match op {
            "blob_put" | "git_bundle_put" | "history_put" | "history_pack" => {
                args.0.get("data").map_or(0, decoded)
            }
            "land" | "project_create" => match args.0.get("files").and_then(Value::as_array) {
                Some(files) if !files.is_empty() && files.iter().all(|f| f["delete"] == true) => {
                    return Ok(());
                }
                Some(files) => files
                    .iter()
                    .map(|f| {
                        let text = f["content"].as_str().map_or(0, |s| s.len() as u64);
                        text + decoded(&f["content_base64"])
                    })
                    .sum(),
                None => 0,
            },
            "import" | "git_import" | "git_push" | "git_bundle_apply" | "history_apply"
            | "push_apply" | "project_copy" => 0,
            _ => return Ok(()),
        };
        let cap = limits.projects_total_quota_gb.saturating_mul(1 << 30);
        let held = |exact: bool| -> Result<u64> {
            let projects = self.all_projects();
            Ok(projects.iter().fold(self.backup_bytes()?, |sum, p| {
                sum.saturating_add(p.used_bytes(exact))
            }))
        };
        if over(cap, incoming, held)?.is_none() {
            return Ok(());
        }
        Err(JigError::new(
            ErrorCode::QuotaExceeded,
            msg!(
                es: "este servidor no admite más contenido: borra algo o pídeselo a quien administra el servidor",
                en: "this server takes no more content: delete something or ask the server administrator"
            ).get(),
        )
        .with_details(json!({"reason": "projects_total"})))
    }

    fn backup_bytes(&self) -> Result<u64> {
        let mut known = lock(&self.backup_bytes);
        if let Some((at, bytes)) = *known
            && at.elapsed() < BACKUP_BYTES_FOR
        {
            return Ok(bytes);
        }
        let bytes = crate::lifecycle::kept_backups(&self.home)?
            .iter()
            .map(|(_, bytes)| bytes)
            .sum();
        *known = Some((Instant::now(), bytes));
        Ok(bytes)
    }

    /// `project_quota(project, quota_bytes?)`: sets the limit (`null` or 0 removes it); without the
    /// argument it only says what it is.
    pub(crate) fn project_quota(&self, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let project = self.project(name)?;
        if let Some(value) = args.0.get("quota_bytes") {
            let quota = match value {
                Value::Null => None,
                v => Some(v.as_u64().ok_or_else(|| {
                    JigError::invalid(
                        msg!(
                            es: "'quota_bytes' debe ser un número de bytes o null",
                            en: "'quota_bytes' must be a number of bytes or null"
                        )
                        .get(),
                    )
                })?)
                .filter(|n| *n > 0),
            };
            project.set_quota(quota)?;
        }
        Ok(json!({"project": name, "quota_bytes": project.quota_bytes()?}))
    }
}

// lang:end
#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::server::Server;

    fn call(server: &Server, id: &str, op: &str, args: Value) -> Value {
        let line = json!({"id": id, "op": op, "args": args}).to_string();
        server.handle_line(line.as_bytes())
    }

    #[test]
    fn a_land_over_the_quota_is_refused_and_usage_says_what_it_takes() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let p = json!({"project": "demo", "dir": src.path()});
        assert_eq!(call(&server, "1", "import", p)["ok"], true);
        let demo = json!({"project": "demo"});
        let before = call(&server, "2", "usage", demo.clone())["result"].clone();
        assert_eq!(before["changes"], 1, "{before}");
        assert_eq!(before["tip_bytes"], 4, "{before}");
        assert!(before["bytes"].as_u64().unwrap() > 0, "{before}");

        let set = call(
            &server,
            "3",
            "project_quota",
            json!({"project": "demo", "quota_bytes": 1}),
        );
        assert_eq!(set["result"]["quota_bytes"], 1, "{set}");
        let started = call(
            &server,
            "4",
            "start",
            json!({"project": "demo", "task": "t", "agent": "ana"}),
        )["result"]
            .clone();
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(path.join("b.txt"), "dos\n").unwrap();
        let land = json!({"folder": started["folder"], "agent": "ana", "motive": "m"});
        let refused = call(&server, "5", "land", land.clone());
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert_eq!(
            std::fs::read_to_string(path.join("b.txt")).unwrap(),
            "dos\n"
        );
        let lifted = json!({"project": "demo", "quota_bytes": null});
        assert_eq!(call(&server, "6", "project_quota", lifted)["ok"], true);
        assert_eq!(call(&server, "7", "land", land)["result"]["tx"], 2);
        let after = call(&server, "8", "usage", demo)["result"].clone();
        assert_eq!(after["changes"], 2, "{after}");
        assert!(
            after["bytes"].as_u64() > before["bytes"].as_u64(),
            "{after}"
        );
    }

    fn start(server: &Server, id: &str, agent: &str) -> (Value, std::path::PathBuf) {
        let args = json!({"project": "demo", "task": agent, "agent": agent});
        let started = call(server, id, "start", args)["result"].clone();
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        let land = json!({"folder": started["folder"], "agent": agent, "motive": "m"});
        (land, path)
    }

    fn reopen(home: &std::path::Path, work: &std::path::Path, intake: super::Intake) -> Server {
        let policy = crate::policy::ServerPolicy {
            intake,
            ..Default::default()
        };
        Server::open_with(home, work, policy).unwrap()
    }

    fn demo() -> (Server, [tempfile::TempDir; 3]) {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let p = json!({"project": "demo", "dir": src.path()});
        assert_eq!(call(&server, "import", "import", p)["ok"], true);
        (server, [home, work, src])
    }

    fn bytes(server: &Server, id: &str) -> u64 {
        call(server, id, "usage", json!({"project": "demo"}))["result"]["bytes"]
            .as_u64()
            .unwrap()
    }

    fn entry_rules(entry_min_bytes: u64, files_per_project: u64) -> super::Intake {
        super::Intake {
            quota: super::EntryQuota {
                entry_min_bytes,
                files_per_project,
            },
            ..Default::default()
        }
    }

    #[test]
    fn empty_files_take_quota_and_deleting_them_still_works() {
        let (server, dirs) = demo();
        drop(server);
        // A dear entry, so that what the manifests weigh does not count in the margin.
        let server = reopen(dirs[0].path(), dirs[1].path(), entry_rules(100_000, 0));
        let demo = json!({"project": "demo"});
        let before = call(&server, "u1", "usage", demo.clone())["result"].clone();
        assert_eq!(before["entries"], 1, "{before}");
        assert_eq!(before["entry_bytes"], 100_000, "{before}");
        let quota = before["bytes"].as_u64().unwrap() + 250_000;
        let args = json!({"project": "demo", "quota_bytes": quota});
        assert_eq!(call(&server, "q", "project_quota", args)["ok"], true);

        let (land, path) = start(&server, "s1", "ana");
        for i in 0..20 {
            std::fs::write(path.join(format!("vacio-{i}.txt")), "").unwrap();
        }
        let refused = call(&server, "l1", "land", land.clone());
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");

        for i in 1..20 {
            std::fs::remove_file(path.join(format!("vacio-{i}.txt"))).unwrap();
        }
        assert_eq!(call(&server, "l2", "land", land.clone())["ok"], true);
        std::fs::remove_file(path.join("vacio-0.txt")).unwrap();
        assert_eq!(call(&server, "l3", "land", land)["ok"], true);
        let after = call(&server, "u2", "usage", demo)["result"].clone();
        assert_eq!(after["entries"], 1, "{after}");
    }

    #[test]
    fn a_project_over_the_file_cap_reads_and_deletes_but_does_not_add() {
        let (server, dirs) = demo();
        let (land, path) = start(&server, "s1", "ana");
        std::fs::write(path.join("b.txt"), "").unwrap();
        std::fs::write(path.join("c.txt"), "").unwrap();
        assert_eq!(call(&server, "l1", "land", land)["ok"], true);
        drop(server);

        // Three files under a cap of two, as a project made before the cap.
        let server = reopen(dirs[0].path(), dirs[1].path(), entry_rules(0, 2));
        let (land, path) = start(&server, "s2", "eva");
        std::fs::write(path.join("d.txt"), "").unwrap();
        let refused = call(&server, "l2", "land", land.clone());
        assert_eq!(
            refused["error"]["details"]["reason"], "files_per_project",
            "{refused}"
        );
        let demo = json!({"project": "demo"});
        assert_eq!(call(&server, "log", "log", demo)["ok"], true);
        std::fs::remove_file(path.join("d.txt")).unwrap();
        std::fs::remove_file(path.join("b.txt")).unwrap();
        let deleted = call(&server, "l3", "land", land);
        assert_eq!(deleted["ok"], true, "{deleted}");

        // At the cap (two files): undoing the deletion crosses it and enters all the same.
        let args = json!({"project": "demo", "tx": deleted["result"]["tx"], "motive": "vuelve"});
        let back = call(&server, "r", "revert", args);
        assert_eq!(back["ok"], true, "{back}");

        let files = json!([{"path": "1", "content": ""}, {"path": "2", "content": ""}, {"path": "3", "content": ""}]);
        let args = json!({"project": "otro", "files": files});
        let refused = call(&server, "p", "project_create", args);
        assert_eq!(
            refused["error"]["details"]["reason"], "files_per_project",
            "{refused}"
        );
    }

    #[test]
    fn bringing_a_reverted_change_back_is_held_to_the_cap() {
        let (server, dirs) = demo();
        let (land, path) = start(&server, "s1", "ana");
        std::fs::write(path.join("b.txt"), "").unwrap();
        let added = call(&server, "l1", "land", land)["result"]["tx"].clone();
        let args = json!({"project": "demo", "tx": added, "motive": "fuera"});
        let undone = call(&server, "r1", "revert", args);
        assert_eq!(undone["ok"], true, "{undone}");
        drop(server);

        let server = reopen(dirs[0].path(), dirs[1].path(), entry_rules(0, 1));
        let tx = undone["result"]["tx"].clone();
        let args = json!({"project": "demo", "tx": tx, "motive": "otra vez"});
        let refused = call(&server, "r2", "revert", args);
        assert_eq!(
            refused["error"]["details"]["reason"], "files_per_project",
            "{refused}"
        );
    }

    #[test]
    fn fifty_trunks_of_a_big_tree_count_only_what_each_adds() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        for i in 0..20_000 {
            std::fs::write(src.path().join(format!("f{i}")), "").unwrap();
        }
        std::fs::write(src.path().join("jig.toml"), "[trunks]\nmax = 60\n").unwrap();
        let server = reopen(home.path(), work.path(), entry_rules(256, 25_000));
        let args = json!({"project": "demo", "dir": src.path(), "quota_bytes": 1 << 30});
        assert_eq!(call(&server, "i", "import", args)["ok"], true);
        for i in 0..50 {
            let args = json!({"project": "demo", "name": format!("t{i}"), "purpose": "p"});
            let made = call(&server, &format!("t{i}"), "trunk_create", args);
            assert_eq!(made["ok"], true, "{made}");
        }
        let taken = usage(&server);
        assert_eq!(taken["entries"], 20_001, "{taken}");
        assert_eq!(taken["entry_bytes"], 20_001 * 256, "{taken}");

        let files = json!([{"path": "nuevo", "content": ""}, {"path": "f0", "content": "x"}]);
        let args = json!({"project": "demo", "trunk": "t0", "motive": "m", "files": files});
        let landed = call(&server, "l", "land", args);
        assert_eq!(landed["ok"], true, "{landed}");
        assert_eq!(usage(&server)["entries"], 20_002);

        let args = json!({"project": "demo", "name": "t0"});
        assert_eq!(call(&server, "c", "trunk_close", args)["ok"], true);
        assert_eq!(usage(&server)["entries"], 20_001);
    }

    #[test]
    fn jigd_toml_sets_the_entry_quota() {
        let home = tempfile::tempdir().unwrap();
        let defaults = super::load_intake(home.path(), None).unwrap().quota;
        assert_eq!(
            (defaults.entry_min_bytes, defaults.files_per_project),
            (256, 1_000_000)
        );
        let file = home.path().join(crate::util::NET_CONFIG_FILE);
        std::fs::write(
            file,
            "[quota]\nentry_min_bytes = 0\nfiles_per_project = 5\n",
        )
        .unwrap();
        let set = super::load_intake(home.path(), None).unwrap().quota;
        assert_eq!((set.entry_min_bytes, set.files_per_project), (0, 5));
    }

    #[test]
    fn two_lands_at_once_cannot_pass_the_quota_together() {
        let (server, _dirs) = demo();
        let agents = [start(&server, "s1", "ana"), start(&server, "s2", "eva")];
        for (i, (_, path)) in agents.iter().enumerate() {
            std::fs::write(path.join(format!("{i}.txt")), vec![b'a' + i as u8; 100_000]).unwrap();
        }
        let quota = bytes(&server, "u1") + 150_000;
        let args = json!({"project": "demo", "quota_bytes": quota});
        assert_eq!(call(&server, "q", "project_quota", args)["ok"], true);
        let replies: Vec<Value> = std::thread::scope(|scope| {
            let lands: Vec<_> = agents
                .iter()
                .enumerate()
                .map(|(i, (land, _))| {
                    let server = &server;
                    scope.spawn(move || call(server, &format!("l{i}"), "land", land.clone()))
                })
                .collect();
            lands.into_iter().map(|l| l.join().unwrap()).collect()
        });
        let landed = replies.iter().filter(|r| r["ok"] == true).count();
        assert_eq!(landed, 1, "{replies:?}");
        assert!(
            replies
                .iter()
                .any(|r| r["error"]["code"] == "QuotaExceeded"),
            "{replies:?}"
        );
        assert!(bytes(&server, "u2") <= quota);

        // Room held for an upload that is being staged counts like stored content.
        let project = server.project("demo").unwrap();
        let held = project.store.blobs().reserve(30_000).unwrap();
        assert!(project.store.blobs().reserve(30_000).is_err());
        drop(held);
        assert!(project.store.blobs().reserve(30_000).is_ok());
    }

    #[test]
    fn a_land_bigger_than_the_limit_stores_nothing() {
        let (server, dirs) = demo();
        drop(server);
        let server = reopen(
            dirs[0].path(),
            dirs[1].path(),
            super::Intake {
                land_max_mb: 1,
                import_max_mb: 1,
                ..Default::default()
            },
        );
        let (land, path) = start(&server, "s", "ana");
        std::fs::write(path.join("datos.csv"), vec![b'x'; 2 << 20]).unwrap();
        let before = bytes(&server, "u1");
        let refused = call(&server, "l", "land", land);
        assert_eq!(
            refused["error"]["details"]["reason"], "land_too_large",
            "{refused}"
        );
        assert!(bytes(&server, "u2") < before + 100_000);
    }

    #[test]
    fn a_readme_with_pictures_and_a_pdf_lands() {
        let (server, _dirs) = demo();
        let (land, path) = start(&server, "s", "ana");
        std::fs::write(path.join("shot.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0").unwrap();
        std::fs::write(path.join("doc.pdf"), b"%PDF-1.7\n%\xe2\xe3\0\0 obj").unwrap();
        let landed = call(&server, "l", "land", land);
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
    }

    #[test]
    fn a_binary_is_refused_with_its_fix_and_an_import_leaves_it_out() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        std::fs::write(src.path().join("tool"), b"\x7fELF\x02\x01\x01").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let p = json!({"project": "demo", "dir": src.path()});
        let imported = call(&server, "1", "import", p)["result"].clone();
        assert_eq!(imported["excluded_count"], 1, "{imported}");
        assert_eq!(imported["excluded"][0]["path"], "tool", "{imported}");
        let started = call(
            &server,
            "2",
            "start",
            json!({"project": "demo", "task": "t", "agent": "ana"}),
        )["result"]
            .clone();
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(path.join("out"), b"\x7fELF\x02\x01\x01").unwrap();
        let land = json!({"folder": started["folder"], "agent": "ana", "motive": "m"});
        let refused = call(&server, "3", "land", land.clone());
        assert_eq!(
            refused["error"]["details"]["reason"], "not_source",
            "{refused}"
        );
        assert_eq!(refused["error"]["details"]["files"][0]["path"], "out");
        std::fs::remove_file(path.join("out")).unwrap();
        std::fs::create_dir_all(path.join("web/dist")).unwrap();
        std::fs::write(path.join("web/dist/app.js"), "x\n").unwrap();
        let landed = call(&server, "4", "land", land);
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
        let show = call(&server, "5", "show", json!({"project": "demo", "tx": 2}));
        assert!(
            show.to_string().contains("doubtful_file: web/dist/app.js"),
            "{show}"
        );
    }

    fn usage(server: &Server) -> Value {
        call(server, "usage", "usage", json!({"project": "demo"}))["result"].clone()
    }

    fn set_quota(server: &Server, quota: u64) {
        let args = json!({"project": "demo", "quota_bytes": quota});
        assert_eq!(call(server, "quota", "project_quota", args)["ok"], true);
    }

    /// Bytes no compression or delta shrinks, `n` of them.
    fn noise(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| b'a' + (i as u8).wrapping_mul(seed) % 26)
            .collect()
    }

    #[test]
    fn what_a_land_refuses_for_room_is_not_kept() {
        let (server, _dirs) = demo();
        let (land, path) = start(&server, "s", "ana");
        let before = bytes(&server, "u1");
        set_quota(&server, before + 150_000);
        // The first fits alone and the second does not: neither may stay.
        std::fs::write(path.join("a-cabe.txt"), noise(100_000, 3)).unwrap();
        std::fs::write(path.join("b-no.txt"), noise(100_000, 7)).unwrap();
        let folder = json!({"folder": land["folder"], "agent": "ana"});
        assert_eq!(call(&server, "p", "photo", folder.clone())["ok"], false);
        let refused = call(&server, "l", "land", land);
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert!(bytes(&server, "u2") < before + 20_000, "{}", usage(&server));
        assert!(path.join("a-cabe.txt").is_file());

        let inline = json!({"project": "demo", "motive": "m", "agent": "eva", "files": [
            {"path": "c.txt", "content": "c".repeat(100_000)},
            {"path": "d.txt", "content": "d".repeat(100_000)},
        ]});
        let refused = call(&server, "i", "land", inline);
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        assert!(bytes(&server, "u3") < before + 40_000, "{}", usage(&server));
    }

    #[test]
    fn gc_frees_what_an_old_refusal_left_in_a_free_folder() {
        let (server, _dirs) = demo();
        let (land, path) = start(&server, "s", "ana");
        let before = bytes(&server, "u1");
        std::fs::write(path.join("viejo.txt"), noise(100_000, 3)).unwrap();
        // As a server before this one left it: a `land` photo, the file gone, the folder free.
        let project = server.project("demo").unwrap();
        let folder = land["folder"].as_str().unwrap();
        project
            .with_folder(folder, |ctx| ctx.photo("land").map(drop))
            .unwrap();
        std::fs::remove_file(path.join("viejo.txt")).unwrap();
        let release = json!({"folder": folder, "agent": "ana"});
        assert_eq!(call(&server, "r", "release", release)["ok"], true);
        set_quota(&server, before + 1_000_000);
        let gc = json!({"project": "demo", "grace_s": 0});
        assert_eq!(call(&server, "g", "gc", gc)["ok"], true);
        assert!(bytes(&server, "u2") < before + 20_000, "{}", usage(&server));
    }

    #[test]
    fn a_full_project_still_shows_syncs_releases_and_is_deleted() {
        let (server, _dirs) = demo();
        let (ana, ana_path) = start(&server, "s1", "ana");
        let (eva, eva_path) = start(&server, "s2", "eva");
        std::fs::write(eva_path.join("de-eva.txt"), "eva\n").unwrap();
        assert_eq!(call(&server, "l", "land", eva.clone())["ok"], true);
        let before = bytes(&server, "u1");
        set_quota(&server, 1);
        std::fs::write(ana_path.join("grande.txt"), noise(100_000, 3)).unwrap();
        let folder = json!({"folder": ana["folder"], "agent": "ana"});
        let status = call(&server, "st", "status", folder.clone());
        assert_eq!(status["result"]["draft"]["total"], 1, "{status}");
        let synced = call(&server, "sy", "sync", folder.clone());
        assert_eq!(synced["ok"], true, "{synced}");
        assert!(ana_path.join("de-eva.txt").is_file());
        assert!(bytes(&server, "u2") < before + 20_000, "{}", usage(&server));
        let released = call(&server, "r", "release", folder);
        assert_eq!(released["result"]["draft_saved"], false, "{released}");
        assert!(bytes(&server, "u3") < before + 20_000, "{}", usage(&server));
        // The folder is handed out again, and the unsaved draft is set aside, not lost.
        let (next, next_path) = start(&server, "s3", "leo");
        assert!(!next_path.join("grande.txt").exists());
        let aside = std::fs::read_dir(next_path.parent().unwrap())
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().contains(".unsaved-"));
        assert!(aside.is_some_and(|a| a.path().join("grande.txt").is_file()));
        for (id, f) in [("r2", &next), ("r3", &eva)] {
            let args = json!({"folder": f["folder"]});
            assert_eq!(call(&server, id, "release", args)["ok"], true);
        }
        let delete = json!({"project": "demo", "confirm": "demo"});
        let deleted = call(&server, "d", "project_delete", delete);
        assert_eq!(deleted["result"]["deleted"], true, "{deleted}");
    }

    #[test]
    fn a_quota_given_at_creation_stops_the_import_and_leaves_nothing() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), noise(100_000, 3)).unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let p = json!({"project": "demo", "dir": src.path(), "quota_bytes": 50_000});
        let refused = call(&server, "1", "import", p);
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        let files = json!([{"path": "a.txt", "content": "a".repeat(100_000)}]);
        let p = json!({"project": "demo", "files": files, "quota_bytes": 50_000});
        let refused = call(&server, "2", "project_create", p);
        assert_eq!(refused["error"]["code"], "QuotaExceeded", "{refused}");
        let left = std::fs::read_dir(home.path().join("projects")).unwrap();
        assert_eq!(left.count(), 0);
        // The default of the server, when nothing is asked.
        drop(server);
        let server = reopen(
            home.path(),
            work.path(),
            super::Intake {
                new_project_quota_mb: Some(1),
                ..Default::default()
            },
        );
        let p = json!({"project": "demo", "dir": src.path()});
        assert_eq!(call(&server, "3", "import", p)["ok"], true);
        assert_eq!(usage(&server)["quota_bytes"], 1 << 20);
    }
}

#[cfg(test)]
mod tree_caps_tests {
    use super::Intake;

    #[test]
    fn private_import_is_off_unless_net_says_so() {
        let home = tempfile::tempdir().unwrap();
        let load = || super::load_intake(home.path(), None).unwrap();
        assert!(!load().import_allow_private);
        let file = home.path().join(crate::util::NET_CONFIG_FILE);
        std::fs::write(file, "[net]\nimport_allow_private = true\n").unwrap();
        assert!(load().import_allow_private);
    }

    #[test]
    fn a_tree_over_its_entries_or_a_history_over_its_changes_is_refused() {
        let caps = Intake::default().tree_caps();
        assert_eq!(
            (caps.per_commit, caps.total_changes, caps.push_commits),
            (200_000, 5_000_000, 10_000)
        );
        caps.check_commit(200_000).unwrap();
        caps.check_total(5_000_000).unwrap();
        let e = caps.check_commit(200_001).unwrap_err();
        assert_eq!(e.details["reason"], "too_many_entries");
        let e = caps.check_total(5_000_001).unwrap_err();
        assert_eq!(e.details["reason"], "too_many_changes_total");
    }
}

#[cfg(test)]
mod limits_tests {
    use serde_json::json;

    #[test]
    fn ping_announces_the_configured_upload_caps() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("jigd.toml"),
            "[intake]\nland_max_mb = 128\npush_commits = 7\nimport_max_mb = 3\nhistory_objects_max = 5000\n\n[quota]\nfiles_per_project = 9\n",
        )
        .unwrap();
        let policy = crate::policy::ServerPolicy {
            intake: super::load_intake(home.path(), None).unwrap(),
            ..Default::default()
        };
        let server = crate::server::Server::open_with(home.path(), work.path(), policy).unwrap();
        let reply = server.handle_value(json!({"id": "", "op": "ping", "args": {}}));
        assert_eq!(
            reply["result"]["limits"],
            json!({"land_max_mb": 128, "land_max_bytes": 128 << 20, "max_file_bytes": 10 << 20,
                   "push_commits": 7, "files_per_project": 9,
                   "history_objects_max": 5000, "import_max_bytes": 3 << 20}),
            "{reply}"
        );
        assert!(reply["result"]["capabilities"].is_array(), "{reply}");
    }

    #[test]
    fn a_cap_on_history_objects_that_makes_no_sense_stops_the_start_and_is_named() {
        let home = tempfile::tempdir().unwrap();
        let load = |value: &str| {
            let text = format!("[intake]\nhistory_objects_max = {value}\n");
            std::fs::write(home.path().join("jigd.toml"), text).unwrap();
            super::load_intake(home.path(), None)
        };
        for wrong in ["0", "999", "10000001", "-5"] {
            let refused = load(wrong).unwrap_err().message;
            assert!(refused.contains("[intake]"), "{wrong}: {refused}");
            if wrong != "-5" {
                assert!(
                    refused.contains("history_objects_max"),
                    "{wrong}: {refused}"
                );
                assert!(refused.contains(wrong), "{wrong}: {refused}");
            }
        }
        for fine in [1_000, 200_000, 10_000_000] {
            assert_eq!(load(&fine.to_string()).unwrap().history_objects_max, fine);
        }
        assert_eq!(super::Intake::default().history_objects_max, 200_000);
    }
}

#[cfg(test)]
mod remembered_tests {
    use super::{MB, over};

    #[test]
    fn a_remembered_size_never_decides_near_the_limit() {
        let limit = 1000 * MB;
        let far = over(limit, 1, |exact| {
            assert!(!exact, "far from the limit nothing is counted again");
            Ok(10 * MB)
        });
        assert_eq!(far.unwrap(), None);
        // Remembered short of what there is: the count decides.
        let short = over(limit, 0, |exact| {
            Ok(if exact { 1001 * MB } else { 900 * MB })
        });
        assert_eq!(short.unwrap(), Some(1001 * MB));
        // Remembered over what there is: nothing is refused for it.
        let long = over(limit, 0, |exact| {
            Ok(if exact { 900 * MB } else { 1001 * MB })
        });
        assert_eq!(long.unwrap(), None);
        let small = over(100, 0, |exact| {
            assert!(exact, "a small limit is always counted");
            Ok(101)
        });
        assert_eq!(small.unwrap(), Some(101));
    }

    #[cfg(unix)]
    #[test]
    fn a_mirror_is_walked_again_only_when_a_directory_of_it_changes() {
        use std::io::Write;

        use super::remembered_below;
        use crate::lifecycle::bytes_below;

        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("git-mirror");
        assert_eq!(remembered_below(&root), 0);
        let objects = root.join("p.git/objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::write(root.join("p.state.json"), "{}").unwrap();
        std::fs::write(objects.join("a"), "uno\n").unwrap();
        // As directories nobody has touched for a while.
        let before = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        for dir in [root.clone(), root.join("p.git"), objects.clone()] {
            let dir = std::fs::File::open(dir).unwrap();
            dir.set_modified(before).unwrap();
        }
        let walked = remembered_below(&root);
        assert_eq!(walked, bytes_below(&root));
        // Written in place: no directory changes, so nothing is listed again.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(objects.join("a"))
            .unwrap();
        file.write_all(b"dos\n").unwrap();
        assert_eq!(remembered_below(&root), walked);
        std::fs::write(objects.join("b"), "tres\n").unwrap();
        assert_eq!(remembered_below(&root), bytes_below(&root));
        std::fs::remove_file(objects.join("a")).unwrap();
        assert_eq!(remembered_below(&root), bytes_below(&root));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(remembered_below(&root), 0);
    }
}
